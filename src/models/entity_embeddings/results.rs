//! Tracks document outcomes independently of queue history.

use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, Condition, ConnectionTrait, DatabaseTransaction, EntityTrait, ExprTrait,
    PaginatorTrait, QueryFilter,
};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::entity_entities::{Column, Entity};
use crate::models::workspace_workspaces;

use super::EmbeddingFailure;

/// The filter that makes a failure current: it belongs to this revision and to the entity's present content.
fn current_failures(workspace_id: Uuid, revision: i64) -> sea_orm::Select<Entity> {
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::DeletedAt.is_null())
        .filter(Column::EmbeddingResultRevision.eq(revision))
        .filter(Column::EmbeddingResultFailed.eq(true))
        .filter(Expr::col(Column::EmbeddingResultToken).equals(Column::EmbeddingSyncToken))
}

pub(crate) async fn count_failed_embeddings(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    revision: i64,
) -> Result<u64, YorishiroError> {
    current_failures(workspace_id, revision)
        .count(conn)
        .await
        .internal()
}

/// One entity whose current embedding failed, without its content.
#[derive(Debug, Clone, serde::Serialize, schemars::JsonSchema)]
pub struct FailedEmbedding {
    pub entity_id: Uuid,
    pub entity_type: String,
    pub error: EmbeddingFailure,
    /// Fixed guidance for `error`, including what to do next.
    pub description: String,
    /// Absent for a failure recorded before reasons were kept.
    pub failed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Whether retrying without changing anything can succeed.
    pub retryable: bool,
}

pub(crate) async fn list_failed_embeddings(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    revision: i64,
    limit: u64,
    offset: u64,
) -> Result<Vec<FailedEmbedding>, YorishiroError> {
    use sea_orm::{QueryOrder, QuerySelect};
    let rows = current_failures(workspace_id, revision)
        .select_only()
        .columns([
            Column::Id,
            Column::EntityType,
            Column::EmbeddingResultError,
            Column::EmbeddingResultFailedAt,
        ])
        .order_by_asc(Column::Id)
        .limit(limit)
        .offset(offset)
        .into_tuple::<(
            Uuid,
            String,
            Option<String>,
            Option<chrono::DateTime<chrono::FixedOffset>>,
        )>()
        .all(conn)
        .await
        .internal()?;
    Ok(rows
        .into_iter()
        .map(|(entity_id, entity_type, error, failed_at)| {
            let error = error
                .as_deref()
                .and_then(EmbeddingFailure::from_db_str)
                .unwrap_or(EmbeddingFailure::Unknown);
            FailedEmbedding {
                entity_id,
                entity_type,
                error,
                description: error.description().to_owned(),
                failed_at: failed_at.map(Into::into),
                retryable: error.retryable(),
            }
        })
        .collect())
}

/// Runs in the transaction that finishes the job attempt, so a lost lease cannot publish a failure.
pub(crate) async fn record_failure(
    txn: &DatabaseTransaction,
    workspace_id: Uuid,
    entity_id: Uuid,
    token: &str,
    revision: i64,
    failure: EmbeddingFailure,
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
        .col_expr(
            Column::EmbeddingResultError,
            Expr::value(failure.as_db_str()),
        )
        .col_expr(
            Column::EmbeddingResultFailedAt,
            Expr::value(chrono::DateTime::<chrono::FixedOffset>::from(
                crate::data::time::now(),
            )),
        )
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(entity_id))
        .filter(Column::EmbeddingSyncToken.eq(token))
        // A duplicate delivery must not mark a document failed once the same content and revision already have a vector.
        // A document that is already failed takes the newest reason and time.
        .filter(
            Condition::any()
                .add(Column::EmbeddingResultFailed.is_null())
                .add(Column::EmbeddingResultFailed.eq(true))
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
        .col_expr(
            Column::EmbeddingResultError,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            Column::EmbeddingResultFailedAt,
            Expr::value(Option::<chrono::DateTime<chrono::FixedOffset>>::None),
        )
        .filter(Column::WorkspaceId.eq(workspace_id));
    if let Some(entity_id) = entity_id {
        update = update.filter(Column::Id.eq(entity_id));
    }
    update.exec(txn).await.internal()?;
    Ok(())
}

/// Drops a recorded failure once the same content has no vector left to repair.
pub(super) async fn clear_failure(
    txn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    token: &str,
) -> Result<(), YorishiroError> {
    Entity::update_many()
        .col_expr(Column::EmbeddingResultFailed, Expr::value(false))
        .col_expr(
            Column::EmbeddingResultError,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            Column::EmbeddingResultFailedAt,
            Expr::value(Option::<chrono::DateTime<chrono::FixedOffset>>::None),
        )
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::Id.eq(entity_id))
        .filter(Column::EmbeddingSyncToken.eq(token))
        .filter(Column::EmbeddingResultFailed.eq(true))
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}
