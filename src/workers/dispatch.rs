//! Admits jobs to the queue under their concurrency policy and recovers dispatches the outbox still holds.

use futures::{StreamExt, stream};
use loco_rs::{app::AppContext, bgworker::BackgroundWorker};
use sea_orm::DatabaseConnection;
use uuid::Uuid;

use super::embedding_sync::{EmbeddingSyncArgs, EmbeddingSyncWorker, WorkerClass};
use super::reindex::{ReindexArgs, ReindexWorker};
use super::target::WorkerTarget;
use crate::controllers::middleware::access_log;
use crate::models::queue_job_lifecycles::{Enqueue, Entity, LifecycleStatus};

pub(super) fn embedding_spec(args: EmbeddingSyncArgs) -> loco_rs::Result<JobSpec> {
    Ok(JobSpec {
        job_name: EmbeddingSyncArgs::JOB_NAME,
        workspace_id: args.workspace_id,
        class: args.worker_class,
        dispatch_payload: serde_json::to_value(args).map_err(loco_rs::Error::wrap)?,
        worker_name: EmbeddingSyncWorker::class_name(),
        use_queue_concurrency: false,
    })
}

pub(crate) async fn dispatch_embeddings(
    ctx: &AppContext,
    workspace_id: Uuid,
    entity_ids: impl IntoIterator<Item = Uuid, IntoIter: Send>,
    txn: &sea_orm::DatabaseTransaction,
) -> Result<(), crate::YorishiroError> {
    use crate::error::ResultExt;

    let mut entity_ids = entity_ids.into_iter();
    let Some(first) = entity_ids.next() else {
        return Ok(());
    };
    let worker_class = super::target::resolve_worker_class(ctx, workspace_id).await?;
    let spec = |entity_id| {
        embedding_spec(EmbeddingSyncArgs {
            lifecycle_id: None,
            workspace_id,
            entity_id,
            worker_class,
        })
    };
    let first = spec(first).internal()?;
    let lifecycle_id = crate::db::new_id();
    let target = resolve_target(ctx, &first, lifecycle_id, Some(txn))
        .await
        .internal()?;
    let remaining = entity_ids.map(|id| (spec(id), crate::db::new_id()));
    for (job, id) in std::iter::once((Ok(first), lifecycle_id)).chain(remaining) {
        dispatch_to_target(ctx, job.internal()?, id, target, Some(txn))
            .await
            .internal()?;
    }
    Ok(())
}

pub(crate) async fn dispatch_reindex(
    ctx: &AppContext,
    args: ReindexArgs,
    txn: Option<&sea_orm::DatabaseTransaction>,
) -> loco_rs::Result<String> {
    let spec = JobSpec {
        job_name: args.job_name(),
        workspace_id: args.workspace_id,
        class: args.worker_class,
        dispatch_payload: serde_json::to_value(&args).map_err(loco_rs::Error::wrap)?,
        worker_name: ReindexWorker::class_name(),
        use_queue_concurrency: true,
    };
    dispatch_job(ctx, spec, txn).await
}

/// Re-enqueues durable dispatch records left queued after a process or provider failure.
pub async fn recover_pending(ctx: &AppContext) -> loco_rs::Result<()> {
    recover_pending_while(ctx, || true).await
}

pub(crate) async fn recover_pending_while(
    ctx: &AppContext,
    keep_running: impl Fn() -> bool + Send + Sync,
) -> loco_rs::Result<()> {
    let db_handle = ctx.shared_store.get::<crate::db::DbHandle>();
    let db = db_handle
        .as_ref()
        .map(crate::db::DbHandle::identity_connection);
    let db = db.as_ref().unwrap_or(&ctx.db);
    let timing = crate::data::settings::configured(ctx)?.dispatch;
    let pending = crate::models::queue_job_dispatch_outbox::due_ids(db)
        .await
        .map_err(loco_rs::Error::wrap)?;
    // Bound provider pressure while letting unrelated deliveries pass a slow publish.
    let keep_running = &keep_running;
    stream::iter(pending).for_each_concurrent(timing.publish_concurrency, |id| async move {
        if !keep_running() {
            return;
        }
        let claim = crate::db::new_id();
        let row = match crate::models::queue_job_dispatch_outbox::claim_dispatch(
            db,
            id,
            claim,
            timing.claim_lease_seconds.into(),
        )
        .await
        {
            Ok(Some(claimed)) => claimed,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(dispatch_id = %id, error = %error, "dispatch outbox: could not claim row");
                return;
            }
        };
        let enqueue_result = tokio::time::timeout(
            timing.enqueue_timeout(),
            enqueue_pending(ctx, &row),
        )
        .await;
        match &enqueue_result {
            Err(_) => {
                tracing::warn!(dispatch_id = %row.id, "publish timed out; provider outcome may be ambiguous");
            }
            Ok(Ok(provider_job_id)) => {
                match crate::models::queue_job_dispatch_outbox::acknowledge_dispatch(
                    db,
                    row.id,
                    claim,
                    provider_job_id,
                )
                .await
                {
                    Ok(true) => {
                        // The acknowledgement transaction also records lifecycle correlation.
                    }
                    Ok(false) => {
                        tracing::warn!(dispatch_id = %row.id, "provider accepted dispatch after its claim lease expired; duplicate risk retained");
                    }
                    Err(error) => {
                        tracing::warn!(dispatch_id = %row.id, error = %error, "provider accepted dispatch but acknowledgement failed");
                    }
                }
            }
            Ok(Err(error)) => tracing::warn!(
                dispatch_id = %row.id,
                job_name = %row.job_name,
                error = %error,
                "dispatch outbox: enqueue failed and will be retried"
            ),
        }
    }).await;
    retry_orphaned_deliveries(ctx, db, timing, keep_running).await
}

/// Asks the provider to retry deliveries it marked failed before their lifecycle was admitted.
///
/// `retry_failed` changes only rows the provider actually failed, so a delivery still waiting in the queue is left untouched. Every attempt, including a failed or timed-out one, records the check so the cooldown bounds repeated provider calls for the same row and later rows still reach the batch. The stop request ends the scan between deliveries.
async fn retry_orphaned_deliveries(
    ctx: &AppContext,
    db: &impl sea_orm::ConnectionTrait,
    timing: crate::data::settings::Dispatch,
    keep_running: impl Fn() -> bool,
) -> loco_rs::Result<()> {
    let Some(queue) = &ctx.queue_provider else {
        return Ok(());
    };
    let older_than = (crate::data::time::now()
        - chrono::Duration::seconds(i64::from(timing.orphaned_grace_seconds)))
    .fixed_offset();
    let deliveries = Entity::orphaned_deliveries(db, older_than, timing.orphaned_batch)
        .await
        .map_err(loco_rs::Error::wrap)?;
    for (lifecycle_id, provider_job_id) in deliveries {
        if !keep_running() {
            break;
        }
        match tokio::time::timeout(
            timing.enqueue_timeout(),
            queue.retry_failed(Some(&provider_job_id)),
        )
        .await
        {
            Ok(Ok(retried)) => {
                if retried > 0 {
                    tracing::info!(
                        lifecycle_id = %lifecycle_id,
                        provider_job_id = %provider_job_id,
                        "retried a delivery the provider had failed before admission"
                    );
                }
            }
            Ok(Err(error)) => tracing::warn!(
                lifecycle_id = %lifecycle_id,
                provider_job_id = %provider_job_id,
                error = %error,
                "could not retry a failed delivery"
            ),
            Err(_) => tracing::warn!(
                lifecycle_id = %lifecycle_id,
                provider_job_id = %provider_job_id,
                "retrying a failed delivery timed out; provider outcome may be ambiguous"
            ),
        }
        if let Err(error) = Entity::mark_delivery_checked(db, lifecycle_id).await {
            tracing::warn!(lifecycle_id = %lifecycle_id, error = %error, "could not record a delivery check");
        }
    }
    Ok(())
}

async fn enqueue_pending(
    ctx: &AppContext,
    row: &crate::models::queue_job_dispatch_outbox::PendingDispatch,
) -> loco_rs::Result<String> {
    let queue = ctx
        .queue_provider
        .as_ref()
        .ok_or(loco_rs::Error::QueueProviderMissing)?;
    queue
        .enqueue(
            row.worker_name.clone(),
            row.queue_name.clone(),
            row.payload.clone(),
            row.tags.clone(),
            row.priority
                .or_else(|| Some(crate::workers::queue::priority(row.worker_class))),
        )
        .await
        .map_err(loco_rs::Error::wrap)?
        .ok_or(loco_rs::Error::QueueProviderMissing)
}

/// What identifies one job to the queue policy, independent of its argument type.
pub(crate) struct JobSpec {
    pub(crate) job_name: &'static str,
    pub(crate) workspace_id: Uuid,
    pub(crate) class: WorkerClass,
    pub(crate) dispatch_payload: serde_json::Value,
    pub(crate) worker_name: String,
    pub(crate) use_queue_concurrency: bool,
}

/// Admits one job: resolves its target, concurrency policy and priority, records the lifecycle row, then hands the job to the target's workers through `enqueue`.
///
/// Every lookup fails closed.
/// A job whose target or capacity policy cannot be determined is recorded as unavailable and refused, rather than enqueued under a guess that would let one class borrow another's reservation or send a tenant's work to the wrong workers.
pub(crate) async fn dispatch_job(
    ctx: &AppContext,
    spec: JobSpec,
    caller_txn: Option<&sea_orm::DatabaseTransaction>,
) -> loco_rs::Result<String> {
    let lifecycle_id = crate::db::new_id();
    let target = resolve_target(ctx, &spec, lifecycle_id, caller_txn).await?;
    dispatch_to_target(ctx, spec, lifecycle_id, target, caller_txn).await
}

async fn resolve_target(
    ctx: &AppContext,
    spec: &JobSpec,
    lifecycle_id: Uuid,
    caller_txn: Option<&sea_orm::DatabaseTransaction>,
) -> loco_rs::Result<WorkerTarget> {
    let class = spec.class.as_db_str();
    match WorkerTarget::for_job(&ctx.db, spec.class, spec.workspace_id).await {
        Ok(target) => Ok(target),
        Err(error) => {
            let diagnostic = format!("worker target lookup failed: {error}");
            refuse(ctx, spec, lifecycle_id, &diagnostic, caller_txn.is_some()).await;
            tracing::error!(workspace_id = %spec.workspace_id, worker_class = class, error = %diagnostic, "queue dispatch refused because the worker target is unknown");
            Err(loco_rs::Error::Message(diagnostic))
        }
    }
}

async fn dispatch_to_target(
    ctx: &AppContext,
    spec: JobSpec,
    lifecycle_id: Uuid,
    target: WorkerTarget,
    caller_txn: Option<&sea_orm::DatabaseTransaction>,
) -> loco_rs::Result<String> {
    let class = spec.class.as_db_str();
    let (plan, concurrency_key, concurrency_limit) = if spec.use_queue_concurrency {
        let policy = match super::queue::concurrency_for(ctx, spec.workspace_id, spec.class).await {
            Ok(policy) => policy,
            Err(error) => {
                refuse(ctx, &spec, lifecycle_id, &error, caller_txn.is_some()).await;
                tracing::error!(workspace_id = %spec.workspace_id, worker_class = class, error = %error, "queue policy unavailable");
                return Err(loco_rs::Error::Message(error));
            }
        };
        (
            Some(policy.plan),
            Some(target.concurrency_key()),
            policy.limit,
        )
    } else {
        (None, None, None)
    };

    let payload = match spec.dispatch_payload {
        serde_json::Value::Object(mut fields) => {
            fields.insert(
                "lifecycle_id".into(),
                serde_json::Value::String(lifecycle_id.to_string()),
            );
            fields.insert(
                "workspace_id".into(),
                serde_json::Value::String(spec.workspace_id.to_string()),
            );
            serde_json::Value::Object(fields)
        }
        value => value,
    };
    let mut owned_txn = None;
    let txn = match caller_txn {
        Some(txn) => txn,
        None => owned_txn.insert(
            crate::models::workspace_workspaces::begin_scope(ctx, spec.workspace_id)
                .await
                .map_err(loco_rs::Error::wrap)?,
        ),
    };
    let tag = super::registry::routing_tag(&spec.worker_name, target);
    crate::models::queue_job_dispatch_outbox::record_in_transaction(
        txn,
        Enqueue {
            id: lifecycle_id,
            job_name: spec.job_name,
            worker_class: spec.class,
            workspace_id: Some(spec.workspace_id),
            plan: plan.as_deref(),
            concurrency_key: concurrency_key.as_deref(),
            concurrency_limit,
        },
        payload,
        spec.worker_name,
        Some(tag.clone()),
        Some(vec![tag]),
    )
    .await
    .map_err(loco_rs::Error::wrap)?;
    if let Some(owned_txn) = owned_txn {
        owned_txn.commit().await.map_err(loco_rs::Error::wrap)?;
    }
    Ok(lifecycle_id.to_string())
}

/// Records a job that was refused before it reached the queue, so the refusal is visible next to the jobs that ran.
///
/// The record is written outside the caller's transaction, which the returned error rolls back.
/// With `detached`, it is written in the background: on SQLite the caller's transaction holds the only write lock until it ends.
async fn refuse(
    ctx: &AppContext,
    spec: &JobSpec,
    lifecycle_id: Uuid,
    diagnostic: &str,
    detached: bool,
) {
    let enqueue = Enqueue {
        id: lifecycle_id,
        job_name: spec.job_name,
        worker_class: spec.class,
        workspace_id: Some(spec.workspace_id),
        plan: None,
        concurrency_key: Some(spec.class.as_db_str()),
        concurrency_limit: Some(0),
    };
    let db = ctx.db.clone();
    let diagnostic = diagnostic.to_owned();
    if !detached {
        return record_refusal(db, enqueue, diagnostic).await;
    }
    // The spawned task does not inherit the request's identifiers, so they are carried over.
    tokio::spawn(access_log::within_request(
        access_log::current_request_id().unwrap_or_else(|| lifecycle_id.to_string()),
        access_log::current_invoker(),
        record_refusal(db, enqueue, diagnostic),
    ));
}

async fn record_refusal(db: DatabaseConnection, enqueue: Enqueue<'static>, diagnostic: String) {
    let lifecycle_id = enqueue.id;
    // One transaction: a `queued` row with no job behind it would never be closed.
    let written = async {
        let txn = crate::db::begin_write(&db).await?;
        Entity::record_enqueue(&txn, enqueue).await?;
        Entity::finish(
            &txn,
            lifecycle_id,
            None,
            LifecycleStatus::Unavailable,
            Some(&diagnostic),
        )
        .await?;
        txn.commit().await
    };
    if let Err(error) = written.await {
        tracing::warn!(lifecycle_id = %lifecycle_id, error = %error, "refused job could not be recorded");
    }
}
