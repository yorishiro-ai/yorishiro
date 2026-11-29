//! The body of an import, held until its worker has applied it.
//!
//! The queue payload names a row here and never carries the body, so the outbox, the queue and the logs never hold entry data.

pub use crate::models::_entities::import_staging::{ActiveModel, Entity, Model};
use sea_orm::{
    ActiveValue::Set, Condition, ConnectionTrait, EntityTrait, QuerySelect, QueryTrait,
    entity::prelude::*,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};

#[loco_rs::prelude::async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let mut this = self;
        this.id = crate::db::generated_id(this.id);
        this.created_at = crate::db::stamped_created_at(insert, this.created_at);
        Ok(this)
    }
}

/// Stores an import body on the transaction that enqueues its job.
pub(crate) async fn stage(
    conn: &impl ConnectionTrait,
    id: Uuid,
    lifecycle_id: Uuid,
    tenant_id: Uuid,
    workspace_id: Uuid,
    body: String,
) -> Result<(), YorishiroError> {
    ActiveModel {
        id: Set(id),
        lifecycle_id: Set(lifecycle_id),
        tenant_id: Set(tenant_id),
        workspace_id: Set(workspace_id),
        body: Set(body),
        ..Default::default()
    }
    .insert(conn)
    .await
    .internal()?;
    Ok(())
}

/// The staged body, or `None` once the import that held it has completed.
pub(crate) async fn body(
    conn: &impl ConnectionTrait,
    id: Uuid,
) -> Result<Option<String>, YorishiroError> {
    Ok(Entity::find_by_id(id)
        .one(conn)
        .await
        .internal()?
        .map(|row| row.body))
}

/// Removes a body that has been applied.
pub(crate) async fn remove(conn: &impl ConnectionTrait, id: Uuid) -> Result<(), YorishiroError> {
    Entity::delete_by_id(id).exec(conn).await.internal()?;
    Ok(())
}

/// Removes old bodies once their job is gone or can no longer run.
pub(crate) async fn purge_before(
    conn: &impl ConnectionTrait,
    cutoff: chrono::DateTime<chrono::FixedOffset>,
) -> Result<u64, YorishiroError> {
    use crate::models::_entities::import_staging::Column;
    use crate::models::_entities::queue_job_lifecycles as jobs;
    use crate::models::queue_job_lifecycles::{LifecycleStatus, MAX_ATTEMPTS};

    let live_jobs = jobs::Entity::find()
        .select_only()
        .column(jobs::Column::Id)
        .filter(
            Condition::any()
                .add(jobs::Column::Status.is_in([
                    LifecycleStatus::Queued.as_db_str(),
                    LifecycleStatus::Running.as_db_str(),
                    LifecycleStatus::Retrying.as_db_str(),
                ]))
                .add(
                    Condition::all()
                        .add(jobs::Column::Status.eq(LifecycleStatus::Failed.as_db_str()))
                        .add(jobs::Column::Attempt.lt(MAX_ATTEMPTS)),
                ),
        );
    Ok(Entity::delete_many()
        .filter(Column::CreatedAt.lt(cutoff))
        .filter(Column::LifecycleId.not_in_subquery(live_jobs.into_query()))
        .exec(conn)
        .await
        .internal()?
        .rows_affected)
}
