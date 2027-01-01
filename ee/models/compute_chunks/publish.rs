//! Chunk issuance and admission: publish.

use super::{
    Action, AuthContext, ChunkStatus, Column, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    DateTime, Entity, EntityTrait, FixedOffset, Model, NodeSession, OptionExt, PaginatorTrait,
    QueryFilter, QuerySelect, ReindexInput, ResultExt, Uuid, YorishiroError, compute_nodes,
    invalid, is_reindex, load_reindex_inputs, lock_parent, parent_is_open, reindex_split,
    workspace_transaction,
};

/// Releases a failed reindex attempt without shortening the node's lease.
pub(crate) async fn fail_reindex_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    let txn = workspace_transaction(db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = finish_node_attempt(
        &txn,
        actor,
        session,
        chunk_id,
        attempt,
        now,
        AttemptOutcome::Failed,
    )
    .await?
    else {
        return Ok(false);
    };
    if !is_reindex(&chunk) {
        return Err(invalid("only reindex chunks accept node failure reports"));
    }
    txn.commit().await.internal()?;
    tracing::info!(
        event = "compute_chunk_failed",
        tenant_id = %actor.tenant_id,
        %chunk_id,
        attempt,
        "compute node reports failed reindex attempt"
    );
    Ok(true)
}

#[derive(Clone, Copy)]
pub struct ReindexVector<'a> {
    pub entity_id: Uuid,
    pub sync_token: &'a str,
    pub vector: &'a [f32],
}

pub struct ReindexSubmission<'a> {
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub model: &'a str,
    pub vectors: &'a [ReindexVector<'a>],
}

/// Stages a trusted tenant node's vectors and completes its attempt in one transaction.
pub async fn stage_reindex_at(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    session: NodeSession,
    submitted: ReindexSubmission<'_>,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    let txn = workspace_transaction(&ctx.db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = finish_node_attempt(
        &txn,
        actor,
        session,
        submitted.chunk_id,
        submitted.attempt,
        now,
        AttemptOutcome::Completed,
    )
    .await?
    else {
        return Ok(false);
    };
    let inputs = load_reindex_inputs(&txn, &chunk).await?;
    let metadata = reindex_metadata(ctx, &txn, chunk.workspace_id).await?;
    if submitted.model != chunk.model_version || metadata.model != chunk.model_version {
        return Err(invalid("embedding model does not match the reindex chunk"));
    }
    stage_vectors(&txn, &chunk, inputs, submitted.vectors, metadata.dimensions).await?;
    super::super::compute_daily_token_usage::settle(&txn, chunk.tenant_id, chunk.id).await?;
    txn.commit().await.internal()?;
    Ok(true)
}

pub(super) async fn reindex_metadata(
    ctx: &loco_rs::app::AppContext,
    txn: &DatabaseTransaction,
    workspace: Uuid,
) -> Result<crate::services::embedding::EmbeddingMetadata, YorishiroError> {
    use std::sync::Arc;

    use crate::services::embedding::{EmbeddingMetadata, EmbeddingProvider};

    let settings = crate::data::settings::configured(ctx).internal()?;
    let deployment = super::super::workspace_embedding_keys::deployment_endpoint(&settings);
    // The stored assignment applies only while licensed, as in the resolver that embeds the chunks.
    if crate::edition::ee::controllers::middleware::edition::is_active(ctx)
        && let Some(metadata) =
            super::super::workspace_embedding_keys::metadata(txn, workspace, deployment).await?
    {
        return Ok(metadata);
    }
    let provider = ctx
        .shared_store
        .get::<Arc<dyn EmbeddingProvider>>()
        .or_not_found("workspace embedding provider is not configured")?;
    Ok(EmbeddingMetadata {
        source: provider.vector_source(),
        model: provider.model_name(),
        dimensions: provider.dimensions(),
        document_prefix: provider.document_prefix().to_owned(),
    })
}

/// Replaces the full workspace index after all chunks of this parent have staged a result.
pub async fn publish_reindex(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    parent_id: Uuid,
) -> Result<bool, YorishiroError> {
    use crate::models::{
        _entities::entity_entities as entities, entity_embeddings,
        workspace_workspaces as workspaces,
    };
    use sea_orm::QueryOrder;

    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(&ctx.db, actor, Action::ReindexWorkspace).await?;
    let parent = lock_parent(&txn, workspace, parent_id).await?;
    if !parent_is_open(&parent)? {
        return Ok(false);
    }
    let chunks = Entity::find()
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::ParentJobId.eq(parent_id))
        .order_by_asc(Column::SplitOrder)
        .all(&txn)
        .await
        .internal()?;
    let Some(first) = chunks.first() else {
        return Ok(false);
    };
    if i32::try_from(chunks.len()).ok() != Some(first.split_count)
        || chunks.iter().any(|chunk| chunk.completed_at.is_none())
    {
        return Ok(false);
    }
    // Another run of this job published already and dropped the staged vectors, so publishing again would empty the index.
    if !workspaces::embedding_reindexing(&txn, workspace).await? {
        return Ok(true);
    }

    let first_split = reindex_split(first)?;
    workspaces::fence_embedding(&txn, workspace, first_split.revision).await?;
    if workspaces::embedding_content_revision(&txn, workspace).await?
        != first_split.content_revision
    {
        return Err(YorishiroError::conflict(
            "workspace entities changed since chunk issuance",
        ));
    }
    let metadata = reindex_metadata(ctx, &txn, workspace).await?;
    let mut end = 0;
    for (order, chunk) in (0..first.split_count).zip(&chunks) {
        let split = reindex_split(chunk)?;
        if chunk.split_order != order
            || chunk.split_count != first.split_count
            || chunk.model_version != metadata.model
            || split.revision != first_split.revision
            || split.content_revision != first_split.content_revision
            || !split.issued_for(&metadata.source)
            || split.start != end
        {
            return Err(YorishiroError::conflict(
                "completed chunks do not cover one reindex snapshot",
            ));
        }
        end = split.end;
    }
    let total = entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace))
        .filter(entities::Column::DeletedAt.is_null())
        .count(&txn)
        .await
        .internal()?;
    if end != total {
        return Err(YorishiroError::conflict(
            "completed chunks do not cover the workspace",
        ));
    }
    copy_staged_vectors(&txn, actor.tenant_id, workspace, parent_id).await?;
    entity_embeddings::restamp_workspace_embedding(
        &txn,
        workspace,
        metadata.model,
        i32::try_from(metadata.dimensions).internal()?,
        &metadata.document_prefix,
        &metadata.source,
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(true)
}

pub(super) async fn copy_staged_vectors(
    txn: &DatabaseTransaction,
    tenant: Uuid,
    workspace: Uuid,
    parent_id: Uuid,
) -> Result<(), YorishiroError> {
    use crate::models::_entities::{
        compute_chunk_results as results, entity_embeddings as vectors, entity_entities as entities,
    };
    use entities::Column as EntityColumn;
    use results::Column as ResultColumn;
    use sea_orm::sea_query::{Expr, JoinType, Query};
    use sea_orm::{ConnectionTrait, ExprTrait, QueryTrait};
    use vectors::Column as VectorColumn;

    let chunks = Entity::find()
        .select_only()
        .column(Column::Id)
        .filter(Column::ParentJobId.eq(parent_id))
        .filter(Column::TenantId.eq(tenant))
        .filter(Column::WorkspaceId.eq(workspace))
        .into_query();
    let scope = results::Entity::find()
        .filter(results::Column::TenantId.eq(tenant))
        .filter(results::Column::WorkspaceId.eq(workspace))
        .filter(results::Column::ChunkId.in_subquery(chunks.clone()));
    let staged = scope.clone().count(txn).await.internal()?;
    vectors::Entity::delete_many()
        .filter(vectors::Column::WorkspaceId.eq(workspace))
        .filter(vectors::Column::TenantId.eq(tenant))
        .exec(txn)
        .await
        .internal()?;

    let source = scope
        .select_only()
        .columns([
            ResultColumn::WorkspaceId,
            ResultColumn::EntityId,
            ResultColumn::TenantId,
            ResultColumn::Embedding,
        ])
        .into_query()
        .join(
            JoinType::InnerJoin,
            entities::Entity,
            Expr::col((results::Entity, ResultColumn::EntityId))
                .equals((entities::Entity, EntityColumn::Id))
                .and(
                    Expr::col((results::Entity, ResultColumn::WorkspaceId))
                        .equals((entities::Entity, EntityColumn::WorkspaceId)),
                )
                .and(
                    Expr::col((results::Entity, ResultColumn::EmbeddingSyncToken))
                        .equals((entities::Entity, EntityColumn::EmbeddingSyncToken)),
                ),
        )
        .to_owned();
    // Copy database-native vector values directly so both backends keep their storage format.
    let insert = Query::insert()
        .into_table(vectors::Entity)
        .columns([
            VectorColumn::WorkspaceId,
            VectorColumn::EntityId,
            VectorColumn::TenantId,
            VectorColumn::Embedding,
        ])
        .select_from(source)
        .internal()?
        .to_owned();
    let written = txn
        .execute_raw(txn.get_database_backend().build(&insert))
        .await
        .internal()?;
    if written.rows_affected() != staged {
        return Err(YorishiroError::conflict(
            "an entity changed since its vector was staged",
        ));
    }
    // The copy is the published one, so the staged vectors have no further reader.
    results::Entity::delete_many()
        .filter(results::Column::TenantId.eq(tenant))
        .filter(results::Column::WorkspaceId.eq(workspace))
        .filter(results::Column::ChunkId.in_subquery(chunks))
        .exec(txn)
        .await
        .internal()?;
    Ok(())
}

pub(super) async fn stage_vectors(
    txn: &DatabaseTransaction,
    chunk: &Model,
    inputs: Vec<ReindexInput>,
    vectors: &[ReindexVector<'_>],
    dimensions: usize,
) -> Result<(), YorishiroError> {
    use crate::models::{_entities::compute_chunk_results as results, entity_embeddings};
    use results::Column;
    use sea_orm::{ConnectionTrait, sea_query::Query};

    let mut supplied = vectors
        .iter()
        .map(|row| (row.entity_id, row))
        .collect::<std::collections::HashMap<_, _>>();
    if supplied.len() != vectors.len() {
        return Err(invalid("reindex result repeats an entity"));
    }
    let backend = txn.get_database_backend();
    for input in inputs {
        let row = supplied
            .remove(&input.entity_id)
            .ok_or_else(|| invalid("reindex result is missing an entity"))?;
        if row.sync_token != input.sync_token {
            return Err(YorishiroError::conflict(
                "entity changed since its vector was computed",
            ));
        }
        entity_embeddings::validate_vector(row.vector, dimensions)?;
        let vector = entity_embeddings::vector_value(backend, row.vector.to_vec())?;
        let insert = Query::insert()
            .into_table(results::Entity)
            .columns([
                Column::ChunkId,
                Column::EntityId,
                Column::TenantId,
                Column::WorkspaceId,
                Column::EmbeddingSyncToken,
                Column::Embedding,
            ])
            .values(
                [
                    chunk.id.into(),
                    input.entity_id.into(),
                    chunk.tenant_id.into(),
                    chunk.workspace_id.into(),
                    input.sync_token.into(),
                    vector,
                ]
                .map(Into::into),
            )
            .internal()?
            .to_owned();
        txn.execute_raw(backend.build(&insert)).await.internal()?;
    }
    if !supplied.is_empty() {
        return Err(invalid(
            "reindex result includes an entity outside the chunk's embedding inputs",
        ));
    }
    Ok(())
}

pub(super) enum AttemptOutcome {
    Completed,
    Failed,
}

pub(super) async fn finish_node_attempt(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
    outcome: AttemptOutcome,
) -> Result<Option<Model>, YorishiroError> {
    use sea_orm::sea_query::Expr;

    let workspace = actor.require_workspace()?;
    let node = compute_nodes::lock_owned(txn, actor, session.id).await?;
    if node.generation != session.generation || node.lease_until.is_none_or(|until| until <= now) {
        return Ok(None);
    }
    let chunk = Entity::find_by_id(chunk_id)
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .one(txn)
        .await
        .internal()?
        .or_not_found("compute chunk was not found")?;
    let parent = lock_parent(txn, workspace, chunk.parent_job_id).await?;
    if !parent_is_open(&parent)? {
        return Ok(None);
    }
    let update = Entity::update_many();
    let update = match outcome {
        AttemptOutcome::Completed => update.col_expr(Column::CompletedAt, Expr::value(now)),
        AttemptOutcome::Failed => {
            update.col_expr(Column::Status, Expr::value(ChunkStatus::Failed.as_db_str()))
        }
    };
    let result = update
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(Column::Id.eq(chunk_id))
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::Status.eq(ChunkStatus::Claimed.as_db_str()))
        .filter(Column::ClaimedNodeId.eq(session.id))
        .filter(Column::ClaimGeneration.eq(session.generation))
        .filter(Column::ClaimAttempt.eq(attempt))
        .filter(Column::CompletedAt.is_null())
        .exec(txn)
        .await
        .internal()?;
    Ok((result.rows_affected == 1).then_some(chunk))
}
