//! A workspace's own worker-class assignment: which compute its embedding-sync jobs run on.
//!
//! Reads and writes go through `ctx.db` (the migration-role connection), not the RLS-scoped tenant pool: `yorishiro_app` has no GRANT on this table, matching `workspace_embedding_keys`.
//!
//! A missing assignment leaves the shared-compute fallback to the caller.

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::workspace_worker_classes::{ActiveModel, Column, Entity};
use crate::models::access_keys::AuthContext;
use crate::models::iam::policy::Action;
use crate::workers::embedding_sync::WorkerClass;
use crate::workers::target::WorkerTarget;
use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;
use sea_orm::{ActiveValue, ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use serde::Serialize;
use uuid::Uuid;

/// What a workspace has configured, for an endpoint to report.
#[derive(Clone, Serialize, schemars::JsonSchema)]
#[schemars(rename = "WorkerClassResponse")]
pub(crate) struct WorkerClassAssignment {
    pub(crate) worker_class: WorkerClass,
}

pub async fn set(
    ctx: &AppContext,
    workspace_id: Uuid,
    worker_class: WorkerClass,
) -> Result<(), YorishiroError> {
    set_on(&ctx.db, ctx, workspace_id, worker_class).await
}

pub(crate) async fn set_as(
    ctx: &AppContext,
    actor: &AuthContext,
    worker_class: WorkerClass,
) -> Result<(), YorishiroError> {
    let txn = super::iam::access::workspace_transaction(
        &ctx.db,
        actor,
        Action::UpdateWorkspaceWorkerClass,
    )
    .await?;
    set_on(&txn, ctx, actor.require_workspace()?, worker_class).await?;
    txn.commit().await.internal()
}

async fn set_on(
    conn: &impl ConnectionTrait,
    ctx: &AppContext,
    workspace_id: Uuid,
    worker_class: WorkerClass,
) -> Result<(), YorishiroError> {
    let target = WorkerTarget::for_job(conn, worker_class, workspace_id).await?;
    let settings = crate::data::settings::configured(ctx).internal()?;
    if !settings.worker_targets.contains(&target.tag()) {
        return Err(YorishiroError::invalid_input(
            format!(
                "worker target {} is not configured for this deployment",
                target.tag()
            ),
            format!(
                "Run a worker with `start --worker={}` and include that tag in settings.worker_targets on the server; this setting declares routing availability, not worker health",
                target.tag()
            ),
        ));
    }
    let active = ActiveModel {
        workspace_id: ActiveValue::Set(workspace_id),
        worker_class: ActiveValue::Set(worker_class.as_db_str().to_string()),
        updated_at: ActiveValue::Set(crate::data::time::now().into()),
        ..Default::default()
    };
    super::stamped::upsert(
        conn,
        active,
        [Column::WorkspaceId],
        [Column::WorkerClass, Column::UpdatedAt],
    )
    .await?;
    Ok(())
}

pub(crate) async fn clear_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
) -> Result<(), YorishiroError> {
    let txn =
        super::iam::access::workspace_transaction(db, actor, Action::DeleteWorkspaceWorkerClass)
            .await?;
    clear(&txn, actor.require_workspace()?).await?;
    txn.commit().await.internal()
}

pub(crate) async fn describe_as(
    db: &sea_orm::DatabaseConnection,
    actor: &AuthContext,
) -> Result<Option<WorkerClassAssignment>, YorishiroError> {
    let txn = super::iam::access::workspace_transaction(db, actor, Action::GetWorkspaceWorkerClass)
        .await?;
    describe(&txn, actor.require_workspace()?).await
}

/// Falls back to `WorkerClass::Shared` afterward.
pub(crate) async fn clear(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}

pub(crate) async fn describe(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<WorkerClassAssignment>, YorishiroError> {
    get(conn, workspace_id)
        .await
        .map(|found| found.map(|worker_class| WorkerClassAssignment { worker_class }))
}

/// The persisted assignment used to route a queued job.
/// `None` means the workspace has configured none, which the resolver reads as "fall back to `WorkerClass::Shared`".
pub(crate) async fn get(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<Option<WorkerClass>, YorishiroError> {
    let row = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .one(conn)
        .await
        .internal()?;
    let Some(row) = row else {
        return Ok(None);
    };
    WorkerClass::from_db_str(&row.worker_class)
        .map(Some)
        .ok_or_else(|| {
            YorishiroError::Internal(
                format!("unknown worker class in database: {}", row.worker_class).into(),
            )
        })
}

/// The enterprise resolver: a workspace's stored assignment while licensed, or shared compute.
pub(crate) struct AssignedWorkerClass(pub(crate) std::sync::Weak<loco_rs::app::SharedStore>);

#[async_trait]
impl crate::workers::target::WorkerClassResolver for AssignedWorkerClass {
    async fn resolve(
        &self,
        conn: &sea_orm::DatabaseConnection,
        workspace_id: Uuid,
    ) -> Result<WorkerClass, YorishiroError> {
        if !super::super::controllers::middleware::edition::active_in_weak(&self.0) {
            return Ok(WorkerClass::Shared);
        }
        Ok(get(conn, workspace_id)
            .await?
            .unwrap_or(WorkerClass::Shared))
    }
}
