//! The dispatch outbox: durable records of jobs waiting to be enqueued, so a crash between recording a job and queueing it loses nothing.

use std::fmt;

use sea_orm::entity::prelude::*;
use sea_orm::{
    ActiveValue::Set, Condition, ConnectionTrait, DatabaseConnection, DbErr, ExprTrait, QueryOrder,
    QuerySelect, TransactionTrait,
};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{
    queue_job_dispatch_outbox as outbox, queue_job_dispatch_outbox::Model,
    queue_job_lifecycles as lifecycle,
};
use crate::models::queue_job_lifecycles::LifecycleStatus;
use crate::workers::{
    embedding_sync::WorkerClass,
    query_embedding::{QueryEmbeddingArgs, QueryEmbeddingWorker},
};
use loco_rs::bgworker::BackgroundWorker;
use serde::Deserialize;

const RETRY_COOLDOWN_SECONDS: i64 = 60;
const RECOVERY_BATCH_SIZE: u64 = 100;

impl fmt::Debug for Model {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("QueueJobDispatchOutbox")
            .field("id", &self.id)
            .field("lifecycle_id", &self.lifecycle_id)
            .field("payload", &"[REDACTED]")
            .field("worker_name", &self.worker_name)
            .field("queue_name", &self.queue_name)
            .field("tags", &self.tags)
            .field("last_attempt_at", &self.last_attempt_at)
            .field("deadline_at", &self.deadline_at)
            .field("published_at", &self.published_at)
            .field("claim_token", &"[REDACTED]")
            .field("claim_until", &self.claim_until)
            .field("priority", &self.priority)
            .field("workspace_id", &self.workspace_id)
            .finish()
    }
}

#[loco_rs::prelude::async_trait]
impl ActiveModelBehavior for outbox::ActiveModel {
    async fn before_save<C>(self, _db: &C, _insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let mut this = self;
        this.id = crate::db::generated_id(this.id);
        Ok(this)
    }
}

#[derive(Clone)]
pub struct PendingDispatch {
    pub id: Uuid,
    pub lifecycle_id: Option<Uuid>,
    pub(crate) job_name: String,
    pub(crate) worker_class: WorkerClass,
    pub payload: Value,
    pub worker_name: String,
    pub queue_name: Option<String>,
    pub tags: Option<Vec<String>>,
    pub deadline_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub workspace_id: Option<Uuid>,
    pub priority: Option<i32>,
}

impl TryFrom<(Model, Option<lifecycle::Model>)> for PendingDispatch {
    type Error = YorishiroError;

    fn try_from((row, lifecycle): (Model, Option<lifecycle::Model>)) -> Result<Self, Self::Error> {
        let tags = row
            .tags
            .map(serde_json::from_value)
            .transpose()
            .internal()?;
        Ok(Self {
            id: row.id,
            lifecycle_id: row.lifecycle_id,
            job_name: lifecycle
                .as_ref()
                .map_or_else(|| "query_embedding".to_owned(), |row| row.job_name.clone()),
            worker_class: lifecycle
                .as_ref()
                .and_then(|row| WorkerClass::from_db_str(&row.worker_class))
                .unwrap_or(WorkerClass::Shared),
            payload: row.payload,
            worker_name: row.worker_name,
            queue_name: row.queue_name,
            tags,
            deadline_at: row.deadline_at,
            workspace_id: row.workspace_id,
            priority: row.priority,
        })
    }
}

fn payload_workspace_id(payload: &Value) -> Option<Uuid> {
    payload
        .get("workspace_id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
}

fn tags_json(tags: Option<Vec<String>>) -> Result<Option<Value>, DbErr> {
    tags.map(serde_json::to_value)
        .transpose()
        .map_err(|error| DbErr::Custom(error.to_string()))
}

/// Records the lifecycle row and its dispatch payload in one transaction.
pub async fn record(
    db: &DatabaseConnection,
    lifecycle: crate::models::queue_job_lifecycles::Enqueue<'_>,
    payload: Value,
    worker_name: String,
    queue_name: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<(), DbErr> {
    let txn = db.begin().await?;
    record_in_transaction(&txn, lifecycle, payload, worker_name, queue_name, tags).await?;
    txn.commit().await
}

/// Records a lifecycle row and its outbox row in the caller's transaction.
pub async fn record_in_transaction(
    txn: &impl ConnectionTrait,
    lifecycle: crate::models::queue_job_lifecycles::Enqueue<'_>,
    mut payload: Value,
    worker_name: String,
    queue_name: Option<String>,
    tags: Option<Vec<String>>,
) -> Result<(), DbErr> {
    let id = lifecycle.id;
    crate::models::queue_job_lifecycles::Entity::record_enqueue(txn, lifecycle).await?;
    if let Value::Object(fields) = &mut payload {
        fields.insert("lifecycle_id".into(), Value::String(id.to_string()));
    }
    outbox::ActiveModel {
        id: Set(id),
        lifecycle_id: Set(Some(id)),
        workspace_id: Set(payload_workspace_id(&payload)),
        payload: Set(payload),
        worker_name: Set(worker_name),
        queue_name: Set(queue_name),
        tags: Set(tags_json(tags)?),
        ..Default::default()
    }
    .insert(txn)
    .await?;
    Ok(())
}

/// Routes the saved payload for a retryable lifecycle back to the queue.
/// Both rows must change in the caller's transaction so the relay cannot observe a partial requeue.
///
/// # Errors
/// Returns an error if the lifecycle is not queued or retrying, or the database operation fails.
pub async fn rearm(
    txn: &sea_orm::DatabaseTransaction,
    lifecycle_id: Uuid,
    tag: String,
) -> Result<(), DbErr> {
    lifecycle::Entity::find_by_id(lifecycle_id)
        .filter(lifecycle::Column::Status.is_in([
            LifecycleStatus::Retrying.as_db_str(),
            LifecycleStatus::Queued.as_db_str(),
        ]))
        .lock_exclusive()
        .one(txn)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("retryable queue lifecycle".into()))?;
    let result = outbox::Entity::update_many()
        .set(outbox::ActiveModel {
            queue_name: Set(Some(tag.clone())),
            tags: Set(Some(serde_json::json!([tag]))),
            last_attempt_at: Set(None),
            published_at: Set(None),
            claim_token: Set(None),
            claim_until: Set(None),
            ..Default::default()
        })
        .filter(outbox::Column::LifecycleId.eq(Some(lifecycle_id)))
        .exec(txn)
        .await?;
    if result.rows_affected == 0 {
        return Err(DbErr::RecordNotFound(
            "lifecycle dispatch outbox row".into(),
        ));
    }
    Ok(())
}

/// Dispatches ready for the relay to publish or expire after the retry cooldown.
pub async fn due_ids(db: &impl ConnectionTrait) -> Result<Vec<Uuid>, YorishiroError> {
    use sea_orm::{
        JoinType,
        sea_query::{Alias, Func, SimpleExpr},
    };

    let now = crate::data::time::now().fixed_offset();
    let cooldown = now - chrono::Duration::seconds(RETRY_COOLDOWN_SECONDS);
    let instant = |expr: SimpleExpr| {
        if crate::db::is_sqlite(db) {
            // SQLite accepts several timestamp text formats. The claim compares exact instants.
            Func::cust(Alias::new("julianday")).arg(expr).into()
        } else {
            expr
        }
    };
    let retry_at = instant(Expr::col((lifecycle::Entity, lifecycle::Column::RetryAt)));
    let last_attempt = instant(Expr::col((outbox::Entity, outbox::Column::LastAttemptAt)));
    let claim_until = instant(Expr::col((outbox::Entity, outbox::Column::ClaimUntil)));
    outbox::Entity::find()
        .join(
            JoinType::LeftJoin,
            outbox::Entity::belongs_to(lifecycle::Entity)
                .from(outbox::Column::LifecycleId)
                .to(lifecycle::Column::Id)
                .into(),
        )
        .filter(outbox::Column::PublishedAt.is_null())
        .filter(
            Condition::any()
                .add(
                    Condition::all()
                        .add(lifecycle::Column::Id.is_not_null())
                        .add(
                            Condition::any()
                                .add(
                                    lifecycle::Column::Status
                                        .eq(LifecycleStatus::Queued.as_db_str()),
                                )
                                .add(
                                    Condition::all()
                                        .add(
                                            lifecycle::Column::Status
                                                .eq(LifecycleStatus::Retrying.as_db_str()),
                                        )
                                        .add(
                                            Condition::any()
                                                .add(lifecycle::Column::RetryAt.is_null())
                                                .add(retry_at.lte(instant(Expr::val(now)))),
                                        ),
                                ),
                        ),
                )
                .add(
                    Condition::all()
                        .add(lifecycle::Column::Id.is_null())
                        .add(outbox::Column::WorkspaceId.is_not_null())
                        .add(outbox::Column::WorkerName.eq(QueryEmbeddingWorker::class_name()))
                        .add(outbox::Column::DeadlineAt.is_not_null()),
                ),
        )
        .filter(
            Condition::any()
                .add(outbox::Column::ClaimUntil.is_null())
                .add(claim_until.lte(instant(Expr::val(now)))),
        )
        .filter(
            Condition::any()
                .add(outbox::Column::LastAttemptAt.is_null())
                .add(last_attempt.lte(instant(Expr::val(cooldown)))),
        )
        .order_by_asc(outbox::Column::Id)
        .limit(RECOVERY_BATCH_SIZE)
        .select_only()
        .column(outbox::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .internal()
}

/// Takes a lease if the dispatch is still due and returns its current payload.
pub async fn claim_dispatch(
    db: &DatabaseConnection,
    id: Uuid,
    claim_token: Uuid,
    lease_seconds: i64,
) -> Result<Option<PendingDispatch>, DbErr> {
    let txn = crate::db::begin_write(db).await?;
    let Some(lifecycle_id) = outbox::Entity::find_by_id(id)
        .select_only()
        .column(outbox::Column::LifecycleId)
        .into_tuple::<Option<Uuid>>()
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    // Rearm and acknowledgement also take the lifecycle lock before the outbox lock.
    let lifecycle = if let Some(lifecycle_id) = lifecycle_id {
        lifecycle::Entity::find_by_id(lifecycle_id)
            .lock_exclusive()
            .one(&txn)
            .await?
    } else {
        None
    };
    let Some(row) = outbox::Entity::find_by_id(id)
        .lock_exclusive()
        .one(&txn)
        .await?
    else {
        return Ok(None);
    };
    let now = crate::data::time::now().fixed_offset();
    let eligible = if let Some(lifecycle) = &lifecycle {
        match LifecycleStatus::from_row(&lifecycle.status)? {
            LifecycleStatus::Queued => true,
            LifecycleStatus::Retrying => !lifecycle.retry_waiting(now),
            _ => false,
        }
    } else {
        row.lifecycle_id.is_none()
            && row.workspace_id.is_some()
            && row.worker_name == QueryEmbeddingWorker::class_name()
            && row.deadline_at.is_some()
    };
    if !eligible
        || row.published_at.is_some()
        || row.claim_until.is_some_and(|until| until > now)
        || row
            .last_attempt_at
            .is_some_and(|at| at > now - chrono::Duration::seconds(RETRY_COOLDOWN_SECONDS))
    {
        return Ok(None);
    }
    let lease_until = now + chrono::Duration::seconds(lease_seconds);
    let dispatch = PendingDispatch::try_from((row, lifecycle))
        .map_err(|error| DbErr::Custom(error.to_string()))?;
    outbox::Entity::update_many()
        .col_expr(outbox::Column::LastAttemptAt, Expr::val(now))
        .col_expr(
            outbox::Column::ClaimToken,
            Expr::val(claim_token.to_string()),
        )
        .col_expr(outbox::Column::ClaimUntil, Expr::val(lease_until))
        .filter(outbox::Column::Id.eq(id))
        .exec(&txn)
        .await?;
    txn.commit().await?;
    Ok(Some(dispatch))
}

/// Records that the provider accepted a claimed dispatch.
pub async fn acknowledge_dispatch(
    db: &DatabaseConnection,
    id: Uuid,
    claim_token: Uuid,
    provider_job_id: &str,
) -> Result<bool, DbErr> {
    let txn = crate::db::begin_write(db).await?;
    let Some(row) = outbox::Entity::find_by_id(id).one(&txn).await? else {
        return Ok(false);
    };
    // Retry writers lock the lifecycle before the outbox row, so acknowledgement does too.
    let lifecycle = if let Some(lifecycle_id) = row.lifecycle_id {
        lifecycle::Entity::find_by_id(lifecycle_id)
            .lock_exclusive()
            .one(&txn)
            .await?
    } else {
        None
    };
    let result = outbox::Entity::update_many()
        .col_expr(
            outbox::Column::PublishedAt,
            Expr::val(crate::data::time::now()),
        )
        .col_expr(outbox::Column::ClaimToken, Expr::val(None::<String>))
        .col_expr(
            outbox::Column::ClaimUntil,
            Expr::val(None::<chrono::DateTime<chrono::FixedOffset>>),
        )
        .filter(outbox::Column::Id.eq(id))
        .filter(outbox::Column::ClaimToken.eq(claim_token.to_string()))
        .filter(Expr::col(outbox::Column::ClaimUntil).gt(Expr::val(crate::data::time::now())))
        .filter(outbox::Column::PublishedAt.is_null())
        .exec(&txn)
        .await?;
    if result.rows_affected != 1 {
        txn.rollback().await?;
        return Ok(false);
    }
    // A fast consumer may start or finish before the provider's enqueue acknowledgement.
    if let Some(lifecycle) = &lifecycle {
        crate::models::queue_job_lifecycles::Entity::mark_dispatched(
            &txn,
            lifecycle.id,
            provider_job_id,
        )
        .await?;
    }
    record_dispatch(
        &txn,
        &row,
        lifecycle.as_ref(),
        "dispatch.publish",
        "success",
    )
    .await?;
    txn.commit().await?;
    Ok(true)
}

/// Drops a dispatch whose deadline passed.
pub(crate) async fn expire(
    db: &DatabaseConnection,
    id: Uuid,
    claim_token: Uuid,
) -> Result<(), DbErr> {
    let txn = crate::db::begin_write(db).await?;
    let Some(row) = outbox::Entity::find_by_id(id).one(&txn).await? else {
        return Ok(());
    };
    let now = crate::data::time::now();
    let deleted = outbox::Entity::delete_many()
        .filter(outbox::Column::Id.eq(id))
        .filter(outbox::Column::ClaimToken.eq(claim_token.to_string()))
        .filter(outbox::Column::ClaimUntil.gt(now))
        .filter(outbox::Column::PublishedAt.is_null())
        .filter(outbox::Column::DeadlineAt.lte(now))
        .exec(&txn)
        .await?;
    if deleted.rows_affected == 1 {
        record_dispatch(&txn, &row, None, "dispatch.expire", "cancelled").await?;
    }
    txn.commit().await
}

/// Removes old interactive dispatches after their callers have stopped waiting.
pub(crate) async fn purge_legacy_queries(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    outbox::Entity::delete_many()
        .filter(outbox::Column::LifecycleId.is_null())
        .filter(outbox::Column::WorkerName.eq(QueryEmbeddingWorker::class_name()))
        .filter(outbox::Column::DeadlineAt.lte(crate::data::time::now()))
        .exec(db)
        .await?;
    Ok(())
}

async fn record_dispatch(
    db: &impl ConnectionTrait,
    row: &Model,
    job: Option<&lifecycle::Model>,
    event: &str,
    outcome: &'static str,
) -> Result<(), DbErr> {
    let (correlation_id, invoked_by) = if let Some(job) = job {
        (job.request_id.clone(), job.invoked_by.clone())
    } else if row.worker_name == QueryEmbeddingWorker::class_name() {
        let args = QueryEmbeddingArgs::deserialize(&row.payload)
            .map_err(|error| DbErr::Custom(error.to_string()))?;
        (
            Some(
                args.correlation_id
                    .unwrap_or_else(|| args.request_id.to_string()),
            ),
            args.invoked_by,
        )
    } else {
        (None, None)
    };
    crate::models::api_events::Call::job(
        correlation_id.unwrap_or_else(|| row.id.to_string()),
        row.lifecycle_id.unwrap_or(row.id),
        event.to_owned(),
        row.workspace_id
            .or_else(|| job.and_then(|job| job.workspace_id)),
        Some(outcome),
        None,
    )
    .with_invoker(invoked_by)
    .with_resources(serde_json::json!([{"detail": {"dispatch_id": row.id}}]))
    .append(db)
    .await
    .map_err(|error| DbErr::Custom(error.to_string()))
}
