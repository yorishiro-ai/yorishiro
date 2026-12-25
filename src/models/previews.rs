//! What a delete or an undo would do, shown without doing it.
//!
//! Each preview runs the real operation inside a savepoint and always rolls it back, so it refuses exactly what the operation refuses and counts exactly what it would touch.

use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter,
    TransactionTrait,
};
use uuid::Uuid;

use super::iam::{
    access::{WorkspaceTarget, permits_iam_action},
    policy::{Action, Resource},
    session::WorkspaceSession,
};
use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::{entity_entities, entity_relations, entity_versions};
use crate::models::access_keys::AuthContext;

/// What deleting a record removes.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct EntityDeletionPreview {
    pub entity_id: Uuid,
    /// True when the workspace keeps no versions, so the row is removed for good.
    pub permanent: bool,
    /// Relations from or to the record, which a restore does not bring back.
    pub relations_removed: u64,
    /// Versions that remain to restore from.
    pub versions_kept: u64,
    pub can_delete: bool,
    pub blocked_reason: Option<String>,
}

/// What deleting one version removes.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct VersionDeletionPreview {
    pub entity_id: Uuid,
    pub version: i32,
    pub versions_remaining: u64,
    /// True when this is the last version of a deleted record, so the record itself is removed for good.
    pub entity_removed: bool,
    pub can_delete: bool,
    pub blocked_reason: Option<String>,
}

/// What undoing a migration job would restore.
#[derive(Debug, serde::Serialize, schemars::JsonSchema)]
pub struct UndoPreview {
    pub migration_job_id: Uuid,
    pub would_restore: Vec<Uuid>,
    /// Records the job touched that no longer exist.
    pub missing: i64,
    /// Records edited since the job, which the undo leaves alone.
    pub changed_since_job: i64,
    /// False for a job that did not record what it wrote: the undo then overwrites later edits.
    pub keeps_later_edits: bool,
    pub can_undo: bool,
    pub blocked_reason: Option<String>,
}

/// A refusal the caller would get, or the error itself when it is not the caller's to fix.
fn refusal(error: YorishiroError) -> Result<String, YorishiroError> {
    match error {
        error @ (YorishiroError::Conflict { .. } | YorishiroError::ValidationFailed { .. }) => {
            Ok(error.to_string())
        }
        error => Err(error),
    }
}

async fn allowed(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    workspace_id: Uuid,
    action: Action,
) -> Result<bool, YorishiroError> {
    let txn: DatabaseTransaction = crate::db::begin_write(&ctx.db).await.internal()?;
    let permitted = permits_iam_action(
        &txn,
        actor,
        action,
        Resource::Workspace {
            tenant_id: actor.tenant_id,
            workspace_id,
        },
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(permitted)
}

fn blocked(permitted: bool, refused: Option<String>) -> Option<String> {
    if permitted {
        refused
    } else {
        Some("these credentials are not allowed to do this".to_owned())
    }
}

async fn versions_of(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<u64, YorishiroError> {
    entity_versions::Entity::find()
        .filter(entity_versions::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_versions::Column::EntityId.eq(entity_id))
        .count(conn)
        .await
        .internal()
}

async fn record_exists(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> Result<bool, YorishiroError> {
    Ok(entity_entities::Entity::find()
        .filter(entity_entities::Column::WorkspaceId.eq(workspace_id))
        .filter(entity_entities::Column::Id.eq(entity_id))
        .count(conn)
        .await
        .internal()?
        > 0)
}

pub(crate) async fn entity_deletion_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    entity_id: Uuid,
) -> Result<EntityDeletionPreview, YorishiroError> {
    let (mut preview, workspace_id) = WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Some(Action::GetEntity),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            super::entity_entities::get(txn, workspace_id, entity_id).await?;
            let relations_removed = entity_relations::Entity::find()
                .filter(entity_relations::Column::WorkspaceId.eq(workspace_id))
                .filter(
                    sea_orm::Condition::any()
                        .add(entity_relations::Column::SourceId.eq(entity_id))
                        .add(entity_relations::Column::TargetId.eq(entity_id)),
                )
                .count(txn)
                .await
                .internal()?;
            let savepoint = txn.begin().await.internal()?;
            let refused =
                match super::entity_entities::delete(&savepoint, workspace_id, entity_id).await {
                    Ok(()) => None,
                    Err(error) => Some(refusal(error)?),
                };
            let permanent =
                refused.is_none() && !record_exists(&savepoint, workspace_id, entity_id).await?;
            let versions_kept = versions_of(&savepoint, workspace_id, entity_id).await?;
            savepoint.rollback().await.internal()?;
            Ok((
                EntityDeletionPreview {
                    entity_id,
                    permanent,
                    relations_removed,
                    versions_kept,
                    can_delete: false,
                    blocked_reason: refused,
                },
                workspace_id,
            ))
        },
    )
    .await?;
    let permitted = allowed(ctx, actor, workspace_id, Action::DeleteEntity).await?;
    preview.blocked_reason = blocked(permitted, preview.blocked_reason);
    preview.can_delete = preview.blocked_reason.is_none();
    Ok(preview)
}

pub(crate) async fn version_deletion_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    entity_id: Uuid,
    version: i32,
) -> Result<VersionDeletionPreview, YorishiroError> {
    let (mut preview, workspace_id) = WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::Entity(entity_id),
        Some(Action::GetEntityVersion),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            // Refuses an unknown version before anything is shown about it.
            super::entity_versions::get(txn, workspace_id, entity_id, version).await?;
            let savepoint = txn.begin().await.internal()?;
            let refused = match super::entity_versions::delete_version(
                &savepoint,
                workspace_id,
                entity_id,
                version,
            )
            .await
            {
                Ok(()) => None,
                Err(error) => Some(refusal(error)?),
            };
            let versions_remaining = versions_of(&savepoint, workspace_id, entity_id).await?;
            let entity_removed = !record_exists(&savepoint, workspace_id, entity_id).await?;
            savepoint.rollback().await.internal()?;
            Ok((
                VersionDeletionPreview {
                    entity_id,
                    version,
                    versions_remaining,
                    entity_removed,
                    can_delete: false,
                    blocked_reason: refused,
                },
                workspace_id,
            ))
        },
    )
    .await?;
    let permitted = allowed(ctx, actor, workspace_id, Action::DeleteEntityVersion).await?;
    preview.blocked_reason = blocked(permitted, preview.blocked_reason);
    preview.can_delete = preview.blocked_reason.is_none();
    Ok(preview)
}

pub(crate) async fn undo_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    job_id: Uuid,
) -> Result<UndoPreview, YorishiroError> {
    let (mut preview, workspace_id) = WorkspaceSession::run(
        ctx,
        actor.clone(),
        WorkspaceTarget::SnapshotJob(job_id),
        Some(Action::GetMigrationJob),
        async |session| {
            let txn = session.txn();
            let workspace_id = session.workspace_id()?;
            let keeps_later_edits =
                super::entity_entities::keeps_later_edits(txn, workspace_id, job_id).await?;
            let savepoint = txn.begin().await.internal()?;
            let report = super::entity_entities::undo_job(&savepoint, workspace_id, job_id).await;
            savepoint.rollback().await.internal()?;
            let mut preview = UndoPreview {
                migration_job_id: job_id,
                would_restore: Vec::new(),
                missing: 0,
                changed_since_job: 0,
                keeps_later_edits,
                can_undo: false,
                blocked_reason: None,
            };
            match report {
                Ok(report) => {
                    preview.would_restore = report.restored_ids;
                    preview.missing = report.missing;
                    preview.changed_since_job = report.changed_since_job;
                }
                Err(error) => preview.blocked_reason = Some(refusal(error)?),
            }
            Ok((preview, workspace_id))
        },
    )
    .await?;
    let permitted = allowed(ctx, actor, workspace_id, Action::UndoMigrationJob).await?;
    preview.blocked_reason = blocked(permitted, preview.blocked_reason);
    preview.can_undo = preview.blocked_reason.is_none();
    Ok(preview)
}
