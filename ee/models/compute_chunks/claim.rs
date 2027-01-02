//! Chunk issuance and admission: claim.

use super::{
    Action, AuthContext, ChunkStatus, Column, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    DateTime, Entity, EntityTrait, FixedOffset, Model, NodeSession, OptionExt, PaginatorTrait,
    QueryFilter, QueryTrait, ResultExt, Uuid, YorishiroError, admit, chunk_entity_ids_in,
    compute_nodes, has_capacity, jobs, lock_parent, open_parent_ids, parent_is_open,
    permits_node_attempt, reindex_metadata, workspace_transaction,
};

#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "ChunkInput")]
pub struct ReindexInput {
    pub entity_id: Uuid,
    pub sync_token: String,
    /// Unprefixed document text. The model's document provider applies its configured prefix.
    pub text: String,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
#[schemars(rename = "ChunkWork")]
pub(crate) struct ReindexClaim {
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub model: String,
    pub dimensions: usize,
    pub document_prefix: String,
    pub inputs: Vec<ReindexInput>,
}

impl std::fmt::Debug for ReindexInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReindexInput")
            .field("entity_id", &self.entity_id)
            .finish_non_exhaustive()
    }
}

pub(super) async fn load_reindex_inputs(
    txn: &DatabaseTransaction,
    chunk: &Model,
) -> Result<Vec<ReindexInput>, YorishiroError> {
    use crate::models::{entity_embeddings, entity_entities};

    let ids = chunk_entity_ids_in(txn, chunk).await?;
    let mut schemas = std::collections::HashMap::new();
    let mut inputs = Vec::new();
    for id in ids {
        let record = entity_entities::get_with_token(txn, chunk.workspace_id, id)
            .await
            .internal()?;
        if let Some(text) = entity_embeddings::reindex::reindex_document(
            txn,
            chunk.workspace_id,
            &record,
            &mut schemas,
        )
        .await?
        {
            inputs.push(ReindexInput {
                entity_id: id,
                sync_token: record.embedding_sync_token,
                text,
            });
        }
    }
    Ok(inputs)
}

pub(crate) async fn next_reindex_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    now: DateTime<FixedOffset>,
) -> Result<Option<Uuid>, YorishiroError> {
    use crate::workers::reindex::ReindexArgs;
    use sea_orm::QueryOrder;

    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(db, actor, Action::ClaimComputeChunk).await?;
    let node = compute_nodes::lock_owned(&txn, actor, session.id).await?;
    if node.generation != session.generation
        || !compute_nodes::is_live(&node, now)
        || !has_capacity(&txn, &node).await?
    {
        return Ok(None);
    }
    let parents = open_parent_ids()
        .filter(jobs::Column::WorkspaceId.eq(workspace))
        .filter(jobs::Column::JobName.eq(ReindexArgs::JOB_NAME))
        .into_query();
    let mut candidates = Entity::find()
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::ModelVersion.eq(&node.model_version))
        .filter(Column::CompletedAt.is_null())
        .filter(Column::ParentJobId.in_subquery(parents))
        .order_by_asc(Column::ParentJobId)
        .order_by_asc(Column::SplitOrder)
        .paginate(&txn, 32);
    while let Some(batch) = candidates.fetch_and_next().await.internal()? {
        for chunk in batch {
            if permits_node_attempt(&chunk, node.id)
                && claim_is_available(&txn, &chunk, now).await?
            {
                return Ok(Some(chunk.id));
            }
        }
    }
    Ok(None)
}

pub(crate) async fn claim_reindex_at(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    now: DateTime<FixedOffset>,
) -> Result<Option<ReindexClaim>, YorishiroError> {
    use crate::workers::reindex::ReindexArgs;

    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(&ctx.db, actor, Action::ClaimComputeChunk).await?;
    let node = compute_nodes::lock_owned(&txn, actor, session.id).await?;
    if node.generation != session.generation || !compute_nodes::is_live(&node, now) {
        return Ok(None);
    }
    let chunk = Entity::find_by_id(chunk_id)
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .one(&txn)
        .await
        .internal()?
        .or_not_found("reindex chunk was not found")?;
    let parent = lock_parent(&txn, workspace, chunk.parent_job_id).await?;
    if parent.job_name != ReindexArgs::JOB_NAME
        || !parent_is_open(&parent)?
        || chunk.model_version != node.model_version
        || chunk.completed_at.is_some()
    {
        return Ok(None);
    }
    // A retry after a lost response reuses the same attempt and consumes no capacity.
    let replay = chunk.status == ChunkStatus::Claimed.as_db_str()
        && chunk.claimed_node_id == Some(session.id)
        && chunk.claim_generation == session.generation;
    let attempt = if replay {
        chunk.claim_attempt
    } else {
        if !permits_node_attempt(&chunk, node.id)
            || !has_capacity(&txn, &node).await?
            || !claim_is_available(&txn, &chunk, now).await?
        {
            return Ok(None);
        }
        let Some(attempt) = admit(&txn, &chunk, session, now).await? else {
            return Ok(None);
        };
        attempt
    };
    let metadata = reindex_metadata(ctx, &txn, workspace).await?;
    if metadata.model != chunk.model_version {
        return Err(YorishiroError::conflict(
            "workspace embedding model changed since chunk issuance",
        ));
    }
    let inputs = load_reindex_inputs(&txn, &chunk).await?;
    if !replay && !reserve_reindex_tokens(ctx, &txn, &chunk, &metadata, &inputs, now).await? {
        return Ok(None);
    }
    txn.commit().await.internal()?;
    if !replay {
        tracing::info!(
            event = "compute_chunk_claimed",
            tenant_id = %actor.tenant_id,
            %chunk_id,
            attempt,
            retry = attempt > 1,
            "compute node claims reindex chunk"
        );
    }
    Ok(Some(ReindexClaim {
        chunk_id,
        attempt,
        model: chunk.model_version,
        dimensions: metadata.dimensions,
        document_prefix: metadata.document_prefix,
        inputs,
    }))
}

pub(super) async fn reserve_reindex_tokens(
    ctx: &loco_rs::app::AppContext,
    txn: &DatabaseTransaction,
    chunk: &Model,
    metadata: &crate::services::embedding::EmbeddingMetadata,
    inputs: &[ReindexInput],
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    use std::sync::Arc;

    use crate::edition::ee::data::compute_daily_limits::DailyTokenLimits;
    use crate::services::embedding::EmbeddingProvider;

    use super::super::compute_daily_token_usage::{Reservation, reserve};

    let Some(limit) = ctx
        .shared_store
        .get::<DailyTokenLimits>()
        .and_then(|limits| limits.for_tenant(chunk.tenant_id))
    else {
        return Ok(true);
    };
    let provider =
        if super::super::workspace_embedding_keys::metadata(txn, chunk.workspace_id, None)
            .await?
            .is_some()
        {
            None
        } else {
            ctx.shared_store.get::<Arc<dyn EmbeddingProvider>>()
        };
    let tokens = inputs
        .iter()
        .map(|input| {
            let text = format!("{}{}", metadata.document_prefix, input.text);
            i64::from(provider.as_ref().map_or_else(
                || crate::services::embedding::estimate_tokens(&text),
                |provider| provider.count_tokens(&text),
            ))
        })
        .sum();
    let reservation = reserve(txn, chunk.tenant_id, chunk.id, tokens, limit, now).await?;
    if reservation == Reservation::Exhausted {
        tracing::debug!(
            event = "compute_daily_token_limit_reached",
            tenant_id = %chunk.tenant_id,
            chunk_id = %chunk.id,
            "daily token limit blocks a new node attempt"
        );
    }
    Ok(reservation == Reservation::Admitted)
}

pub(super) async fn claim_is_available(
    txn: &DatabaseTransaction,
    chunk: &Model,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    use crate::models::_entities::compute_nodes::{Column as NodeColumn, Entity as NodeEntity};

    if chunk.status == ChunkStatus::Failed.as_db_str() {
        return Ok(true);
    }
    let Some(node_id) = chunk.claimed_node_id else {
        return Ok(chunk.status == ChunkStatus::Pending.as_db_str());
    };
    // Workspace authorization holds the same tenant lock used by node renew, stop and rejoin.
    let previous = NodeEntity::find_by_id(node_id)
        .filter(NodeColumn::TenantId.eq(chunk.tenant_id))
        .one(txn)
        .await
        .internal()?
        .or_not_found("previous compute node was not found")?;
    Ok(previous.generation != chunk.claim_generation
        || previous.lease_until.is_none_or(|until| until <= now))
}
