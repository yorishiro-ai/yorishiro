//! Chunk issuance and admission: fallback.

use super::{
    Action, AuthContext, Column, ColumnTrait, DatabaseTransaction, DateTime, Entity, EntityTrait,
    FixedOffset, Model, OptionExt, QueryFilter, ReindexVector, ResultExt, Uuid, WorkerTarget,
    YorishiroError, claim_is_available, compute_nodes, has_capacity, load_reindex_inputs,
    lock_parent, parent_is_open, permits_node_attempt, reindex_metadata, reindex_split,
    stage_vectors, workspace_transaction,
};

pub(super) fn serves_fallback(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
) -> Result<bool, YorishiroError> {
    let settings = ctx
        .config
        .settings::<crate::data::settings::Settings>()
        .internal()?;
    Ok(settings.serves_worker_queue(&WorkerTarget::Tenant(actor.tenant_id).tag()))
}

pub(super) async fn fallback_candidate(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    chunk_id: Uuid,
    now: DateTime<FixedOffset>,
) -> Result<Option<Model>, YorishiroError> {
    use crate::models::_entities::compute_nodes::{Column as NodeColumn, Entity as NodeEntity};

    let workspace = actor.require_workspace()?;
    let chunk = Entity::find_by_id(chunk_id)
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .one(txn)
        .await
        .internal()?
        .or_not_found("compute chunk was not found")?;
    if chunk.completed_at.is_some() {
        return Ok(None);
    }
    let parent = lock_parent(txn, workspace, chunk.parent_job_id).await?;
    if !parent_is_open(&parent)? || !claim_is_available(txn, &chunk, now).await? {
        return Ok(None);
    }
    let candidates = NodeEntity::find()
        .filter(NodeColumn::TenantId.eq(chunk.tenant_id))
        .filter(NodeColumn::OwnerUserId.is_not_null())
        .filter(NodeColumn::ModelVersion.eq(&chunk.model_version))
        .filter(NodeColumn::Status.eq(compute_nodes::NodeStatus::Active.as_db_str()))
        .all(txn)
        .await
        .internal()?;
    for node in candidates {
        if permits_node_attempt(&chunk, node.id)
            && compute_nodes::is_live(&node, now)
            && has_capacity(txn, &node).await?
        {
            return Ok(None);
        }
    }
    Ok(Some(chunk))
}

pub(super) async fn mark_fallback_completed(
    txn: &DatabaseTransaction,
    chunk: &Model,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    use sea_orm::sea_query::Expr;

    let changed = Entity::update_many()
        .col_expr(Column::CompletedAt, Expr::value(now))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(chunk.id))
        .filter(Column::TenantId.eq(chunk.tenant_id))
        .filter(Column::WorkspaceId.eq(chunk.workspace_id))
        .filter(Column::ClaimAttempt.eq(chunk.claim_attempt))
        .filter(Column::CompletedAt.is_null())
        .exec(txn)
        .await
        .internal()?;
    Ok(changed.rows_affected == 1)
}

/// Computes a reindex chunk on its tenant's fallback worker when no node can take it.
pub async fn try_reindex_fallback(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    chunk_id: Uuid,
) -> Result<bool, YorishiroError> {
    use crate::models::workspace_workspaces as workspaces;
    use crate::services::embedding::{EmbedKind, EmbeddingProviderAvailability};

    if !serves_fallback(ctx, actor)? {
        return Ok(false);
    }
    let now = || crate::data::time::database_instant(crate::data::time::now());
    let txn = workspace_transaction(&ctx.db, actor, Action::ReindexWorkspace).await?;
    let Some(prepared) = fallback_candidate(&txn, actor, chunk_id, now()).await? else {
        return Ok(false);
    };
    let inputs = load_reindex_inputs(&txn, &prepared).await?;
    txn.commit().await.internal()?;
    tracing::info!(
        event = "compute_chunk_fallback_selected",
        tenant_id = %actor.tenant_id,
        %chunk_id,
        prior_attempts = prepared.claim_attempt,
        "tenant-private worker starts reindex fallback"
    );

    let provider = workspaces::embedding_provider(ctx, prepared.workspace_id)
        .await?
        .filter(|provider| provider.availability() != EmbeddingProviderAvailability::Disabled)
        .ok_or_else(|| YorishiroError::BackendUnavailable {
            message: "no embedding provider is configured".into(),
        })?;
    if provider.model_name() != prepared.model_version
        || provider.workspace_revision() != Some(reindex_split(&prepared)?.revision)
    {
        return Err(YorishiroError::conflict(
            "workspace embedding provider changed since chunk issuance",
        ));
    }
    let mut embeddings = Vec::with_capacity(inputs.len());
    for input in &inputs {
        embeddings.push(provider.embed_as(EmbedKind::Document, &input.text).await?);
    }
    let vectors = inputs
        .iter()
        .zip(&embeddings)
        .map(|(input, vector)| ReindexVector {
            entity_id: input.entity_id,
            sync_token: &input.sync_token,
            vector,
        })
        .collect::<Vec<_>>();

    let txn = workspace_transaction(&ctx.db, actor, Action::ReindexWorkspace).await?;
    let completed_at = now();
    let Some(chunk) = fallback_candidate(&txn, actor, chunk_id, completed_at).await? else {
        return Ok(false);
    };
    if chunk.claim_attempt != prepared.claim_attempt || chunk.split != prepared.split {
        return Ok(false);
    }
    let current = load_reindex_inputs(&txn, &chunk).await?;
    workspaces::check_embedding_assignment(&txn, chunk.workspace_id, provider.as_ref()).await?;
    // The provider can change without the revision moving, and one reindex holds one source's vectors.
    if provider.vector_source()
        != reindex_metadata(ctx, &txn, chunk.workspace_id)
            .await?
            .source
    {
        return Err(YorishiroError::conflict(
            "workspace embedding provider changed since chunk issuance",
        ));
    }
    if !mark_fallback_completed(&txn, &chunk, completed_at).await? {
        return Ok(false);
    }
    stage_vectors(&txn, &chunk, current, &vectors, provider.dimensions()).await?;
    super::super::compute_daily_token_usage::settle(&txn, chunk.tenant_id, chunk.id).await?;
    txn.commit().await.internal()?;
    tracing::info!(
        event = "compute_chunk_fallback",
        tenant_id = %actor.tenant_id,
        %chunk_id,
        prior_attempts = chunk.claim_attempt,
        "tenant-private worker completes reindex chunk"
    );
    Ok(true)
}
