//! The durable request and result of one semantic-search query embedding.
//!
//! The server opens a `pending` row and enqueues a job naming it, a worker completes it with the vector, and the server consumes the finished row.
//! Every transition is fenced on the current status, so a late worker cannot overwrite an expired or consumed request.

use chrono::Duration;
use sea_orm::ActiveValue::Set;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::Expr;
use sea_orm::{ConnectionTrait, QueryFilter, QuerySelect, QueryTrait};

pub use crate::models::_entities::query_embedding_requests::{ActiveModel, Column, Entity, Model};

use crate::error::ResultExt;
use crate::error::YorishiroError;
use crate::models::db_enum::db_enum;
use crate::services::embedding::VectorSource;

db_enum! {
    /// Matches `status`'s CHECK constraint string-for-string.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum QueryEmbeddingStatus {
        Pending = "pending",
        Succeeded = "succeeded",
        Failed = "failed",
        Expired = "expired",
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueryOutcome {
    Pending,
    /// The row was deleted by the read that returned this, as for `Failed` and `Expired`.
    Ready {
        vector: Vec<f32>,
        model: String,
        source: VectorSource,
    },
    Failed(String),
    Expired,
}

fn retention_expiry(retention_seconds: u64) -> Result<DateTimeWithTimeZone, DbErr> {
    i64::try_from(retention_seconds)
        .ok()
        .and_then(Duration::try_seconds)
        .and_then(|ttl| crate::data::time::now().checked_add_signed(ttl))
        .map(crate::data::time::database_instant)
        .ok_or_else(|| DbErr::Custom("query embedding retention is out of range".into()))
}

crate::models::stamped::stamped_behavior!(id, created, updated);

impl Entity {
    /// Opens a `pending` request for `query_text` and returns its id.
    /// The row expires `retention_seconds` from now, whether or not anyone reads it.
    pub async fn open(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        query_text: &str,
        retention_seconds: u64,
        deadline_at: DateTimeWithTimeZone,
    ) -> Result<Uuid, DbErr> {
        let id = crate::db::new_id();
        ActiveModel {
            id: Set(id),
            workspace_id: Set(workspace_id),
            query_text: Set(query_text.to_owned()),
            status: Set(QueryEmbeddingStatus::Pending.as_db_str().to_owned()),
            expires_at: Set(retention_expiry(retention_seconds)?),
            deadline_at: Set(crate::data::time::database_instant(deadline_at.to_utc())),
            ..Default::default()
        }
        .insert(db)
        .await?;
        Ok(id)
    }

    /// The request `id` of `workspace_id` if it is still waiting for a worker and has not passed its expiry.
    pub async fn find_pending(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<Option<Model>, DbErr> {
        let request = Self::find_by_id(id)
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Status.eq(QueryEmbeddingStatus::Pending.as_db_str()))
            .one(db)
            .await?;
        // This is a primary-key lookup. Compare decoded instants to preserve precision on SQLite.
        let now = crate::data::time::now();
        Ok(request.filter(|row| row.expires_at > now && row.deadline_at > now))
    }

    /// Stores `vector` for a request that is still `pending`.
    /// Returns `false` when the request was already expired, consumed or purged, so a late result is discarded rather than resurrected.
    pub async fn complete(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
        vector: &[f32],
        model: &str,
        source: &VectorSource,
    ) -> Result<bool, DbErr> {
        use crate::models::_entities::{tenant_tenants, workspace_workspaces};

        let dimensions = i32::try_from(vector.len())
            .map_err(|_| DbErr::Custom("query vector is too wide to store".into()))?;
        let active_tenants = tenant_tenants::Entity::find()
            .select_only()
            .column(tenant_tenants::Column::Id)
            .filter(tenant_tenants::Column::DisabledAt.is_null());
        let active_workspaces = workspace_workspaces::Entity::find()
            .select_only()
            .column(workspace_workspaces::Column::Id)
            .filter(
                workspace_workspaces::Column::TenantId.in_subquery(active_tenants.into_query()),
            );
        let now = crate::data::time::now();
        let result = Self::update_many()
            .col_expr(
                Column::Status,
                Expr::value(QueryEmbeddingStatus::Succeeded.as_db_str()),
            )
            .col_expr(Column::ResultVector, Expr::value(serde_json::json!(vector)))
            .col_expr(Column::Dimensions, Expr::value(dimensions))
            .col_expr(Column::Model, Expr::value(model.to_owned()))
            .col_expr(Column::VectorSource, Expr::value(serde_json::json!(source)))
            .col_expr(Column::CompletedAt, Expr::value(now))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(Column::Id.eq(id))
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::WorkspaceId.in_subquery(active_workspaces.into_query()))
            .filter(Column::Status.eq(QueryEmbeddingStatus::Pending.as_db_str()))
            .exec(db)
            .await?;
        Ok(result.rows_affected == 1)
    }

    /// Records why a `pending` request could not be answered.
    /// Returns `false` when it was no longer pending.
    pub async fn fail(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
        error: &str,
    ) -> Result<bool, DbErr> {
        let now = crate::data::time::now();
        let result = Self::update_many()
            .col_expr(
                Column::Status,
                Expr::value(QueryEmbeddingStatus::Failed.as_db_str()),
            )
            .col_expr(Column::Error, Expr::value(error.to_owned()))
            .col_expr(Column::CompletedAt, Expr::value(now))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(Column::Id.eq(id))
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Status.eq(QueryEmbeddingStatus::Pending.as_db_str()))
            .exec(db)
            .await?;
        Ok(result.rows_affected == 1)
    }

    /// Marks a request nobody answered in time as `expired`.
    /// Returns `false` when a worker finished it first, in which case the caller reads the result instead.
    pub async fn expire(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<bool, DbErr> {
        let result = Self::update_many()
            .col_expr(
                Column::Status,
                Expr::value(QueryEmbeddingStatus::Expired.as_db_str()),
            )
            .col_expr(Column::UpdatedAt, Expr::value(crate::data::time::now()))
            .filter(Column::Id.eq(id))
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Status.eq(QueryEmbeddingStatus::Pending.as_db_str()))
            .exec(db)
            .await?;
        Ok(result.rows_affected == 1)
    }

    pub(crate) async fn is_pending(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<Option<bool>, DbErr> {
        Self::find_by_id(id)
            .filter(Column::WorkspaceId.eq(workspace_id))
            .select_only()
            .column(Column::Status)
            .into_tuple::<String>()
            .one(db)
            .await
            .map(|status| status.map(|status| status == QueryEmbeddingStatus::Pending.as_db_str()))
    }

    /// Consumes a finished request.
    /// The delete and read run in one statement, so at most one consumer gets the outcome.
    ///
    /// # Errors
    /// Returns `Internal` when the delete fails or the stored vector is malformed.
    pub async fn take(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<Option<QueryOutcome>, YorishiroError> {
        let finished = Self::delete_many()
            .filter(Column::Id.eq(id))
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Status.ne(QueryEmbeddingStatus::Pending.as_db_str()))
            .exec_with_returning(db)
            .await
            .internal()?;
        finished.into_iter().next().map(outcome).transpose()
    }

    pub(crate) async fn discard(
        db: &impl ConnectionTrait,
        workspace_id: Uuid,
        id: Uuid,
    ) -> Result<(), DbErr> {
        Self::delete_by_id(id)
            .filter(Column::WorkspaceId.eq(workspace_id))
            .exec(db)
            .await?;
        Ok(())
    }

    /// Deletes every request past its expiry, whatever its status, and returns how many.
    pub async fn purge_expired(db: &impl ConnectionTrait) -> Result<u64, DbErr> {
        let result = Self::delete_many()
            .filter(Column::ExpiresAt.lt(crate::data::time::now()))
            .exec(db)
            .await?;
        Ok(result.rows_affected)
    }
}

fn outcome(row: Model) -> Result<QueryOutcome, YorishiroError> {
    let status = QueryEmbeddingStatus::from_db_str(&row.status).ok_or_else(|| {
        YorishiroError::Internal(format!("unknown query embedding status {:?}", row.status).into())
    })?;
    match status {
        QueryEmbeddingStatus::Succeeded => {
            let vector = row
                .result_vector
                .and_then(|value| serde_json::from_value::<Vec<f32>>(value).ok())
                .filter(|vector| {
                    row.dimensions
                        .is_some_and(|width| usize::try_from(width) == Ok(vector.len()))
                })
                .ok_or_else(|| {
                    YorishiroError::Internal("the stored query embedding is malformed".into())
                })?;
            Ok(QueryOutcome::Ready {
                vector,
                model: row.model.unwrap_or_default(),
                // A row without one reads as the deployment's, which no workspace endpoint's stored vectors accept.
                source: row
                    .vector_source
                    .map(serde_json::from_value)
                    .transpose()
                    .internal()?
                    .unwrap_or_default(),
            })
        }
        QueryEmbeddingStatus::Failed => Ok(QueryOutcome::Failed(
            row.error
                .unwrap_or_else(|| "query embedding failed".to_owned()),
        )),
        QueryEmbeddingStatus::Expired => Ok(QueryOutcome::Expired),
        QueryEmbeddingStatus::Pending => Ok(QueryOutcome::Pending),
    }
}
