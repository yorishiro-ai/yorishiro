//! Admits jobs to the queue under their concurrency policy and recovers dispatches the outbox still holds.

use futures::{StreamExt, stream};
use loco_rs::{app::AppContext, bgworker::BackgroundWorker};
use uuid::Uuid;

use super::embedding_sync::{EmbeddingSyncArgs, EmbeddingSyncWorker, WorkerClass};
use super::reindex::{ReindexArgs, ReindexWorker};
use super::target::WorkerTarget;
use crate::models::queue_job_lifecycles::{Enqueue, Entity, LifecycleStatus};

pub(crate) async fn dispatch_embedding(
    ctx: &AppContext,
    args: EmbeddingSyncArgs,
) -> loco_rs::Result<String> {
    dispatch_job(ctx, embedding_spec(args)?, None).await
}

fn embedding_spec(args: EmbeddingSyncArgs) -> loco_rs::Result<JobSpec> {
    Ok(JobSpec {
        job_name: EmbeddingSyncArgs::JOB_NAME,
        workspace_id: args.workspace_id,
        class: args.worker_class,
        dispatch_payload: serde_json::to_value(args).map_err(loco_rs::Error::wrap)?,
        worker_name: EmbeddingSyncWorker::class_name(),
        use_queue_concurrency: false,
    })
}

pub(super) async fn dispatch_embeddings(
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

/// How long a published delivery may wait without admission before its provider job is checked.
const ORPHANED_DELIVERY_GRACE_SECONDS: i64 = 5 * 60;
/// Bounds provider calls per scheduler run.
const ORPHANED_DELIVERY_BATCH: u64 = 50;

/// Asks the provider to retry deliveries it marked failed before their lifecycle was admitted.
///
/// `retry_failed` changes only rows the provider actually failed, so a delivery still waiting in
/// the queue is left untouched. Every attempt, including a failed or timed-out one, records the
/// check so the cooldown bounds repeated provider calls for the same row and later rows still
/// reach the batch. The stop request ends the scan between deliveries.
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
        - chrono::Duration::seconds(ORPHANED_DELIVERY_GRACE_SECONDS))
    .fixed_offset();
    let deliveries = Entity::orphaned_deliveries(db, older_than, ORPHANED_DELIVERY_BATCH)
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
            if let Some(txn) = caller_txn {
                refuse(txn, spec, lifecycle_id, None, class, 0, &diagnostic).await;
            } else {
                refuse(&ctx.db, spec, lifecycle_id, None, class, 0, &diagnostic).await;
            }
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
                if let Some(txn) = caller_txn {
                    refuse(txn, &spec, lifecycle_id, None, class, 0, &error).await;
                } else {
                    refuse(&ctx.db, &spec, lifecycle_id, None, class, 0, &error).await;
                }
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
    let owned_txn = if caller_txn.is_none() {
        Some(
            crate::models::workspace_workspaces::begin_scope(ctx, spec.workspace_id)
                .await
                .map_err(loco_rs::Error::wrap)?,
        )
    } else {
        None
    };
    let txn = caller_txn.or(owned_txn.as_ref()).ok_or_else(|| {
        loco_rs::Error::Message("dispatch requires a recording transaction".into())
    })?;
    let tag = super::registry::routing_tag(ctx, &spec.worker_name, target)?;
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
async fn refuse(
    db: &impl sea_orm::ConnectionTrait,
    spec: &JobSpec,
    lifecycle_id: Uuid,
    plan: Option<&str>,
    concurrency_key: &str,
    concurrency_limit: i32,
    diagnostic: &str,
) {
    if let Err(error) = Entity::record_enqueue(
        db,
        Enqueue {
            id: lifecycle_id,
            job_name: spec.job_name,
            worker_class: spec.class,
            workspace_id: Some(spec.workspace_id),
            plan,
            concurrency_key: Some(concurrency_key),
            concurrency_limit: Some(concurrency_limit),
        },
    )
    .await
    {
        tracing::warn!(lifecycle_id = %lifecycle_id, error = %error, "refused job could not be recorded");
        return;
    }
    close_unavailable(db, lifecycle_id, diagnostic).await;
}

async fn close_unavailable(
    db: &impl sea_orm::ConnectionTrait,
    lifecycle_id: Uuid,
    diagnostic: &str,
) {
    if let Err(error) = Entity::finish(
        db,
        lifecycle_id,
        None,
        LifecycleStatus::Unavailable,
        Some(diagnostic),
    )
    .await
    {
        tracing::warn!(lifecycle_id = %lifecycle_id, error = %error, "unavailable job could not be closed");
    }
}
