//! Embeds a search query on a worker, because the API and MCP server holds no embedding model.
//!
//! The server opens a `pending` row in `query_embedding_requests`, enqueues a [`QueryEmbeddingWorker`] job that names it, and polls the row for a bounded time.
//! The worker reads the text, resolves the workspace's provider, embeds it as a query, checks the width against the workspace's tables, and completes the row.
//! A failure is recorded on the row and also returned to Loco, so the provider job shows as failed.
//!
//! The job is not admitted through the lifecycle table: a search is waiting for it, so it must neither queue behind a class's concurrency limit nor be retried after the request has expired.
//! It travels to the shared target like documents do, so any worker serving the shared target answers searches; its priority puts a waiting search ahead of document backlog on that target.
//! A job whose row is gone or no longer pending is a late delivery and does nothing.

use std::time::Duration;

use loco_rs::app::AppContext;
use loco_rs::bgworker::BackgroundWorker;
use loco_rs::prelude::async_trait;
use sea_orm::DatabaseTransaction;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use tracing::Instrument;
use uuid::Uuid;

use crate::data::settings::QueryEmbedding;
use crate::error::YorishiroError;
use crate::error::{OptionExt, ResultExt};
use crate::models::query_embedding_requests::{Entity as Requests, QueryOutcome};
use crate::models::search;
use crate::services::embedding::EmbedKind;
use crate::workers::embedding_sync::WorkerClass;
use crate::workers::target::WorkerTarget;

/// How long a client is told to wait before retrying a search no worker answered.
const RETRY_AFTER: Duration = Duration::from_secs(1);
const QUERY_EMBEDDING_PRIORITY: i32 = 1000;

/// What a query job carries: which request to answer and whose it is.
/// The text stays in the row, so the job payload holds no user content.
#[derive(Clone, Serialize, Deserialize)]
pub struct QueryEmbeddingArgs {
    pub request_id: Uuid,
    pub workspace_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invoked_by: Option<String>,
}

/// The worker type for [`QueryEmbeddingArgs`].
pub struct QueryEmbeddingWorker {
    ctx: AppContext,
}

#[async_trait]
impl BackgroundWorker<QueryEmbeddingArgs> for QueryEmbeddingWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: QueryEmbeddingArgs) -> loco_rs::Result<()> {
        // The message, not the HTTP-shaped conversion: Loco stores this text as the failed job's diagnostic, so an operator reads the cause in the queue.
        answer(&self.ctx, &args).await.map_err(loco_rs::Error::wrap)
    }
}

/// Answers one request: stores the vector, or records why it could not.
async fn answer(ctx: &AppContext, args: &QueryEmbeddingArgs) -> Result<(), YorishiroError> {
    let workspace_id = args.workspace_id;
    let Some(request) = Requests::find_pending(&ctx.db, workspace_id, args.request_id)
        .await
        .internal()?
    else {
        tracing::debug!(request_id = %args.request_id, "query embedding: request is gone or no longer pending");
        return Ok(());
    };

    let correlation_id = args
        .correlation_id
        .clone()
        .unwrap_or_else(|| request.id.to_string());
    let span = tracing::info_span!("query_embedding", %correlation_id, job_id = %request.id, %workspace_id);
    let event = |outcome| {
        crate::models::api_events::Call::job(
            correlation_id.clone(),
            request.id,
            "query_embedding".into(),
            Some(workspace_id),
            outcome,
            None,
        )
        .with_invoker(args.invoked_by.clone())
    };
    let started = Instant::now();
    record_event(ctx, event(None)).await;
    let result = store_answer(ctx, &request).instrument(span).await;
    let (outcome, error) = match &result {
        Ok(true) => ("success", None),
        Ok(false) => ("cancelled", None),
        Err(error) => (
            "failed",
            Some((error.trail_code().to_owned(), error.trail_message())),
        ),
    };
    record_event(
        ctx,
        event(Some(outcome))
            .with_error(error)
            .with_latency(started.elapsed()),
    )
    .await;
    result.map(|_| ())
}

async fn record_event(ctx: &AppContext, event: crate::models::api_events::JobEnd) {
    if let Err(error) = event.append(&ctx.db).await {
        tracing::warn!(%error, "could not record query embedding audit event");
    }
}

async fn store_answer(
    ctx: &AppContext,
    request: &crate::models::query_embedding_requests::Model,
) -> Result<bool, YorishiroError> {
    let workspace_id = request.workspace_id;
    match embed(ctx, workspace_id, &request.query_text, request.deadline_at).await {
        Ok((vector, model)) => {
            let stored = Requests::complete(&ctx.db, workspace_id, request.id, &vector, &model)
                .await
                .internal()?;
            if !stored {
                tracing::info!(request_id = %request.id, "query embedding: the search stopped waiting, result discarded");
            }
            Ok(stored)
        }
        Err(error) => {
            if let Err(record) =
                Requests::fail(&ctx.db, workspace_id, request.id, &error.to_string()).await
            {
                tracing::warn!(request_id = %request.id, error = %record, "query embedding: could not record the failure");
            }
            Err(error)
        }
    }
}

async fn embed(
    ctx: &AppContext,
    workspace_id: Uuid,
    query_text: &str,
    deadline_at: chrono::DateTime<chrono::FixedOffset>,
) -> Result<(Vec<f32>, String), YorishiroError> {
    let provider = crate::models::workspace_workspaces::embedding_provider(ctx, workspace_id)
        .await?
        .ok_or_else(|| YorishiroError::BackendUnavailable {
            message: "no embedding provider is configured on the worker".into(),
        })?;
    let concurrency = ctx
        .shared_store
        .get::<std::sync::Arc<tokio::sync::Semaphore>>()
        .or_internal("embedding concurrency missing")?;
    let _permit = concurrency.acquire_owned().await.internal()?;
    if deadline_at <= crate::data::time::now().fixed_offset() {
        return Err(YorishiroError::ProviderBusy {
            message: "query embedding caller deadline elapsed before provider start".into(),
            retry_after: RETRY_AFTER,
        });
    }
    let tenant_id =
        crate::models::workspace_workspaces::get_workspace_tenant(&ctx.db, workspace_id).await?;
    crate::models::tenant_tenants::Model::require_active(&ctx.db, tenant_id).await?;
    let started = Instant::now();
    let vector = provider.embed_as(EmbedKind::Query, query_text).await;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        "query embedding provider finished"
    );
    let vector = vector?;
    search::check_query_width(&ctx.db, workspace_id, vector.len()).await?;
    Ok((vector, provider.model_name()))
}

/// Embeds `query_text` for a search by asking a worker, and waits a bounded time for the answer.
///
/// `tenant_id` and `workspace_id` come from the verified access key.
/// On PostgreSQL every read and write of the request row runs on the tenant pool inside that workspace's scope, so row level security applies; SQLite is single-tenant.
/// There is no fallback: when no worker answers in time the search fails, because a lexical result would silently differ from the semantic one the caller asked for.
///
/// # Errors
/// - `ProviderBusy` (503 with a retry hint) when no worker answered within `timeout_ms`.
/// - `BackendUnavailable` (503) when the job could not be queued or the worker recorded a failure.
/// - `Internal` when the request row cannot be read or holds a malformed result.
pub async fn embed_query(
    ctx: &AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
    query_text: &str,
) -> Result<Vec<f32>, YorishiroError> {
    let configured = crate::data::settings::configured(ctx).internal()?;
    let settings = configured.query_embedding;
    let queue = ctx
        .queue_provider
        .as_ref()
        .ok_or_else(|| YorishiroError::BackendUnavailable {
            message: "no queue provider is configured for query embedding".into(),
        })?;
    let target = WorkerTarget::for_job(&ctx.db, WorkerClass::Shared, workspace_id).await?;
    let scope = Scope {
        ctx,
        tenant_id,
        workspace_id,
    };

    let caller_started = Instant::now();
    let deadline_at = crate::data::time::now()
        + chrono::Duration::milliseconds(i64::try_from(settings.timeout_ms).unwrap_or(i64::MAX));
    let request_id = scope
        .open(
            query_text,
            settings.retention_seconds,
            deadline_at.fixed_offset(),
        )
        .await?;
    let args = QueryEmbeddingArgs {
        request_id,
        workspace_id,
        correlation_id: crate::controllers::middleware::access_log::current_request_id(),
        invoked_by: crate::controllers::middleware::access_log::current_invoker(),
    };
    let dispatch_started = Instant::now();
    let deadline = caller_started + Duration::from_millis(settings.timeout_ms);
    let dispatch_deadline = deadline
        .min(dispatch_started + Duration::from_millis(configured.dispatch.enqueue_timeout_ms));
    let delivery = tokio::time::timeout_at(
        dispatch_deadline,
        queue.enqueue(
            QueryEmbeddingWorker::class_name(),
            Some(target.queue()),
            &args,
            Some(vec![target.tag()]),
            Some(QUERY_EMBEDDING_PRIORITY),
        ),
    )
    .await;
    let (outcome, failure) = match delivery {
        Ok(Ok(Some(_))) => ("success", None),
        Ok(Ok(None)) => (
            "failed",
            Some("the queue provider did not accept the query embedding".to_owned()),
        ),
        Ok(Err(error)) => (
            "failed",
            Some(format!("could not enqueue the query embedding: {error}")),
        ),
        Err(_) => (
            "timeout",
            Some("query embedding submission timed out; queue delivery is uncertain".to_owned()),
        ),
    };
    if failure.is_some() {
        // The provider may still deliver the job after a timeout.
        // Remove the request so that delivery cannot write back a result.
        if let Err(error) = scope.discard(request_id).await {
            tracing::warn!(%request_id, %error, "could not discard the query embedding request");
        }
    }
    record_event(
        ctx,
        crate::models::api_events::Call::job(
            args.correlation_id
                .unwrap_or_else(|| request_id.to_string()),
            request_id,
            "dispatch.publish".into(),
            Some(workspace_id),
            Some(outcome),
            None,
        )
        .with_invoker(args.invoked_by)
        .with_resources(serde_json::json!([{"detail":{"dispatch_id": request_id}}]))
        .with_latency(dispatch_started.elapsed()),
    )
    .await;
    if let Some(message) = failure {
        return Err(YorishiroError::BackendUnavailable { message });
    }

    let result = wait(&scope, request_id, settings, caller_started).await;
    tracing::info!(job_id = %request_id, %workspace_id, elapsed_ms = caller_started.elapsed().as_millis(), "query embedding wait finished");
    result
}

/// Polls until the request finishes or `timeout_ms` has passed, then expires it.
///
/// Each iteration sleeps at most `poll_interval_ms` and never past the deadline, so the number of reads is bounded by `timeout_ms / poll_interval_ms + 1`.
async fn wait(
    scope: &Scope<'_>,
    request_id: Uuid,
    settings: QueryEmbedding,
    caller_started: Instant,
) -> Result<Vec<f32>, YorishiroError> {
    let interval = Duration::from_millis(settings.poll_interval_ms);
    let deadline = caller_started + Duration::from_millis(settings.timeout_ms);
    loop {
        match scope.read(request_id).await? {
            Some(QueryOutcome::Pending) => {}
            finished => return finished_result(finished),
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(interval.min(remaining)).await;
    }

    // Fence the timeout: a worker that completed the row between the last read and now wins, and its result is read instead of discarded.
    if scope.expire(request_id).await? {
        scope.read(request_id).await?;
        return Err(YorishiroError::ProviderBusy {
            message: format!(
                "no embedding worker answered the query within {} ms",
                settings.timeout_ms
            ),
            retry_after: RETRY_AFTER,
        });
    }
    finished_result(scope.read(request_id).await?)
}

fn finished_result(outcome: Option<QueryOutcome>) -> Result<Vec<f32>, YorishiroError> {
    match outcome {
        Some(QueryOutcome::Ready { vector, .. }) => Ok(vector),
        Some(QueryOutcome::Failed(message)) => Err(YorishiroError::BackendUnavailable {
            message: format!("the query could not be embedded: {message}"),
        }),
        Some(QueryOutcome::Expired | QueryOutcome::Pending) => Err(YorishiroError::ProviderBusy {
            message: "the query embedding request expired before a worker answered".into(),
            retry_after: RETRY_AFTER,
        }),
        None => Err(YorishiroError::BackendUnavailable {
            message: "the query embedding request was purged before its result was read".into(),
        }),
    }
}

/// One workspace's view of the request table: a short transaction per step, so no connection is held while waiting.
struct Scope<'a> {
    ctx: &'a AppContext,
    tenant_id: Uuid,
    workspace_id: Uuid,
}

impl Scope<'_> {
    async fn begin(&self) -> Result<DatabaseTransaction, YorishiroError> {
        crate::db::begin_workspace(self.ctx, self.tenant_id, self.workspace_id).await
    }

    async fn open(
        &self,
        query_text: &str,
        retention_seconds: u64,
        deadline_at: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<Uuid, YorishiroError> {
        let txn = self.begin().await?;
        let id = Requests::open(
            &txn,
            self.workspace_id,
            query_text,
            retention_seconds,
            deadline_at,
        )
        .await
        .internal()?;
        txn.commit().await.internal()?;
        Ok(id)
    }

    async fn read(&self, request_id: Uuid) -> Result<Option<QueryOutcome>, YorishiroError> {
        let txn = self.begin().await?;
        let pending = Requests::is_pending(&txn, self.workspace_id, request_id)
            .await
            .internal()?;
        txn.commit().await.internal()?;
        match pending {
            Some(true) => return Ok(Some(QueryOutcome::Pending)),
            None => return Ok(None),
            Some(false) => {}
        }
        let txn = self.begin().await?;
        let outcome = Requests::take(&txn, self.workspace_id, request_id).await?;
        txn.commit().await.internal()?;
        Ok(outcome)
    }

    async fn expire(&self, request_id: Uuid) -> Result<bool, YorishiroError> {
        let txn = self.begin().await?;
        let expired = Requests::expire(&txn, self.workspace_id, request_id)
            .await
            .internal()?;
        txn.commit().await.internal()?;
        Ok(expired)
    }

    async fn discard(&self, request_id: Uuid) -> Result<(), YorishiroError> {
        let txn = self.begin().await?;
        Requests::discard(&txn, self.workspace_id, request_id)
            .await
            .internal()?;
        txn.commit().await.internal()
    }
}
