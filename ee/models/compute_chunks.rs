//! Durable chunk issuance and admission for contributed compute.

use chrono::{DateTime, FixedOffset};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction,
    EntityTrait, PaginatorTrait, QueryFilter, QuerySelect, QueryTrait, Set,
};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::_entities::compute_chunks::{ActiveModel, Column, Entity, Model};
use crate::models::iam::access::run_tenant;
use crate::models::queue_job_lifecycles::{self as jobs, LifecycleStatus};
use crate::models::{access_keys::AuthContext, iam::policy::Action};
use crate::workers::target::WorkerTarget;

use super::{
    compute_nodes::{self, NodeSession, invalid},
    iam::access::workspace_transaction,
};

crate::models::db_enum::db_enum! {
    #[derive(Clone, Copy)]
    pub enum ChunkStatus {
        Pending = "pending",
        Claimed = "claimed",
        Failed = "failed",
    }
}

mod capacity;
mod claim;
mod fallback;
mod issue;
mod publish;

pub(crate) use self::capacity::*;
pub use self::claim::*;
pub use self::fallback::*;
pub use self::issue::*;
pub use self::publish::*;

const MAX_REINDEX_NODE_ATTEMPTS: i32 = 3;

fn permits_node_attempt(chunk: &Model, node_id: Uuid) -> bool {
    !is_reindex(chunk)
        || (chunk.claim_attempt < MAX_REINDEX_NODE_ATTEMPTS
            && (chunk.status != ChunkStatus::Failed.as_db_str()
                || chunk.claimed_node_id != Some(node_id)))
}

fn is_reindex(chunk: &Model) -> bool {
    chunk.split.get("revision").is_some()
}

async fn admit(
    txn: &DatabaseTransaction,
    chunk: &Model,
    session: NodeSession,
    now: DateTime<FixedOffset>,
) -> Result<Option<i32>, YorishiroError> {
    use sea_orm::sea_query::Expr;

    let attempt = chunk
        .claim_attempt
        .checked_add(1)
        .ok_or_else(|| YorishiroError::conflict("chunk attempt exhausted"))?;
    let result = Entity::update_many()
        .col_expr(
            Column::Status,
            Expr::value(ChunkStatus::Claimed.as_db_str()),
        )
        .col_expr(Column::ClaimedNodeId, Expr::value(session.id))
        .col_expr(Column::ClaimGeneration, Expr::value(session.generation))
        .col_expr(Column::ClaimAttempt, Expr::value(attempt))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(chunk.id))
        .filter(Column::TenantId.eq(chunk.tenant_id))
        .filter(Column::WorkspaceId.eq(chunk.workspace_id))
        .filter(Column::Status.eq(&chunk.status))
        .filter(Column::ClaimAttempt.eq(chunk.claim_attempt))
        .filter(Column::CompletedAt.is_null())
        .exec(txn)
        .await
        .internal()?;
    Ok((result.rows_affected == 1).then_some(attempt))
}

async fn lock_parent(
    txn: &DatabaseTransaction,
    workspace: Uuid,
    id: Uuid,
) -> Result<jobs::Model, YorishiroError> {
    jobs::Entity::find_by_id(id)
        .filter(jobs::Column::WorkspaceId.eq(workspace))
        .lock_exclusive()
        .one(txn)
        .await
        .internal()?
        .or_not_found("parent job was not found")
}

fn parent_is_open(parent: &jobs::Model) -> Result<bool, YorishiroError> {
    let status = LifecycleStatus::from_row(&parent.status).internal()?;
    Ok(matches!(
        status,
        LifecycleStatus::Queued | LifecycleStatus::Running | LifecycleStatus::Retrying
    ))
}
