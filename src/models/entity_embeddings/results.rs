//! Tracks document outcomes independently of queue history.

use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, EntityTrait, ExprTrait,
    QueryFilter, SelectExt,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::entity_entities::{Column, Entity};
use crate::models::workspace_workspaces;

pub(crate) async fn has_failed_embeddings(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    revision: i64,
) -> Result<bool, YorishiroError> {
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::EmbeddingResultRevision.eq(revision))
        .filter(Column::EmbeddingResultFailed.eq(true))
        .filter(Expr::col(Column::EmbeddingResultToken).equals(Column::EmbeddingSyncToken))
        .exists(conn)
        .await
        .internal()
}

/// Runs in the transaction that finishes the job attempt, so a lost lease cannot publish a failure.
pub(crate) async fn record_failure(
    txn: &DatabaseTransaction,
    workspace_id: Uuid,
    entity_id: Uuid,
    token: &str,
    revision: i64,
) -> Result<(), YorishiroError> {
    match workspace_workspaces::fence_embedding(txn, workspace_id, revision).await {
        Ok(()) => {}
        Err(
            YorishiroError::Conflict { .. }
            | YorishiroError::NotFound { .. }
            | YorishiroError::Unauthenticated,
        ) => return Ok(()),
        Err(error) => return Err(error),
    }
    Entity::update_many()
        .col_expr(Column::EmbeddingResultToken, Expr::value(token))
        .col_expr(Column::EmbeddingResultRevision, Expr::value(revision))
        .col_expr(Column::EmbeddingResultFailed, Expr::value(true))
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(entity_id))
        .filter(Column::EmbeddingSyncToken.eq(token))
        .filter(
            Condition::any()
                .add(Column::EmbeddingResultFailed.is_null())
                .add(Column::EmbeddingResultToken.ne(token))
                .add(Column::EmbeddingResultRevision.ne(revision)),
        )
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}

pub(super) async fn record_success(
    txn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Option<Uuid>,
    revision: i64,
) -> Result<(), YorishiroError> {
    let mut update = Entity::update_many()
        .col_expr(
            Column::EmbeddingResultToken,
            Expr::col(Column::EmbeddingSyncToken),
        )
        .col_expr(Column::EmbeddingResultRevision, Expr::value(revision))
        .col_expr(Column::EmbeddingResultFailed, Expr::value(false))
        .filter(Column::WorkspaceId.eq(workspace_id));
    if let Some(entity_id) = entity_id {
        update = update.filter(Column::Id.eq(entity_id));
    }
    update.exec(txn).await.internal()?;
    Ok(())
}
