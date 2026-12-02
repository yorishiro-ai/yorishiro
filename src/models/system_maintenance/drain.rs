//! Outstanding application work during a database cutover.

use sea_orm::{
    AccessMode, ColumnTrait, DatabaseConnection, EntityTrait, IsolationLevel, PaginatorTrait,
    QueryFilter, TransactionTrait,
};
use serde::Serialize;

use crate::error::{ResultExt, YorishiroError};
use crate::models::{
    _entities::queue_job_dispatch_outbox as dispatch, query_embedding_requests as queries,
    queue_job_lifecycles as jobs,
};

use super::{MaintenanceMode, get};

#[derive(Serialize)]
pub(crate) struct OutstandingWork {
    lifecycle_jobs: u64,
    pending_queries: u64,
    unpublished_legacy_dispatches: u64,
}

impl OutstandingWork {
    pub(crate) const fn is_empty(&self) -> bool {
        self.lifecycle_jobs == 0
            && self.pending_queries == 0
            && self.unpublished_legacy_dispatches == 0
    }
}

/// Counts logical work in a single snapshot while operators have suspended intake.
pub(crate) async fn outstanding(
    db: &DatabaseConnection,
) -> Result<OutstandingWork, YorishiroError> {
    let txn = if crate::db::is_sqlite(db) {
        db.begin().await.internal()?
    } else {
        db.begin_with_config(
            Some(IsolationLevel::RepeatableRead),
            Some(AccessMode::ReadOnly),
        )
        .await
        .internal()?
    };
    // Semantic search can enqueue interactive work during read-only maintenance.
    if get(&txn).await?.mode != MaintenanceMode::FullLock {
        return Err(YorishiroError::Conflict {
            message: "enter full_lock maintenance before checking cutover drain status".into(),
        });
    }

    let lifecycle_jobs = jobs::Entity::find()
        .filter(jobs::Column::Status.is_in([
            jobs::LifecycleStatus::Queued.as_db_str(),
            jobs::LifecycleStatus::Running.as_db_str(),
            jobs::LifecycleStatus::Retrying.as_db_str(),
        ]))
        .count(&txn)
        .await
        .internal()?;
    let pending_queries = queries::Entity::find()
        .filter(queries::Column::Status.eq(queries::QueryEmbeddingStatus::Pending.as_db_str()))
        .count(&txn)
        .await
        .internal()?;
    let unpublished_legacy_dispatches = dispatch::Entity::find()
        .filter(dispatch::Column::LifecycleId.is_null())
        .filter(dispatch::Column::PublishedAt.is_null())
        .count(&txn)
        .await
        .internal()?;
    txn.commit().await.internal()?;

    Ok(OutstandingWork {
        lifecycle_jobs,
        pending_queries,
        unpublished_legacy_dispatches,
    })
}
