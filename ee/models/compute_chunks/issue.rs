//! Chunk issuance and admission: issue.

use super::{
    Action, ActiveModel, ActiveModelTrait, AuthContext, ChunkStatus, Column, ColumnTrait,
    DatabaseTransaction, Entity, EntityTrait, LifecycleStatus, Model, PaginatorTrait, QueryFilter,
    QuerySelect, ResultExt, Set, Uuid, Value, YorishiroError, invalid, jobs, lock_parent,
    parent_is_open, reindex_metadata, workspace_transaction,
};

pub struct ChunkSpec<'a> {
    pub order: i32,
    pub split_count: i32,
    pub model_version: &'a str,
    pub range: std::ops::Range<i64>,
}

pub(super) async fn issue_split(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    parent: &jobs::Model,
    split: &ChunkSpec<'_>,
    range: Value,
) -> Result<Uuid, YorishiroError> {
    let workspace = actor.require_workspace()?;
    let existing = Entity::find()
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::ParentJobId.eq(parent.id))
        .filter(Column::SplitOrder.eq(split.order))
        .one(txn)
        .await
        .internal()?;
    let id = if let Some(row) = existing {
        if row.split_count != split.split_count
            || row.model_version != split.model_version
            || row.split != range
        {
            return Err(YorishiroError::conflict(
                "chunk already records a different split",
            ));
        }
        row.id
    } else {
        if !parent_is_open(parent)? {
            return Err(YorishiroError::conflict("parent job no longer admits work"));
        }
        ActiveModel {
            tenant_id: Set(actor.tenant_id),
            workspace_id: Set(workspace),
            parent_job_id: Set(parent.id),
            split_order: Set(split.order),
            split_count: Set(split.split_count),
            model_version: Set(split.model_version.into()),
            split: Set(range),
            status: Set(ChunkStatus::Pending.as_db_str().into()),
            claimed_node_id: Set(None),
            claim_generation: Set(0),
            claim_attempt: Set(0),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()?
        .id
    };
    Ok(id)
}

pub(super) async fn issue_reindex_ranges(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    parent: &jobs::Model,
    model_version: &str,
    total: u64,
    chunk_size: u64,
    (revision, content_revision, source): (i64, i64, Option<&str>),
) -> Result<Vec<Uuid>, YorishiroError> {
    let split_count = i32::try_from(total.div_ceil(chunk_size))
        .map_err(|_| invalid("reindex splits into too many chunks"))?;
    let (total, chunk_size) = (
        i64::try_from(total).internal()?,
        i64::try_from(chunk_size).internal()?,
    );
    let mut ids = Vec::new();
    for order in 0..split_count {
        let start = i64::from(order) * chunk_size;
        let end = total.min(start.saturating_add(chunk_size));
        let id = issue_split(
            txn,
            actor,
            parent,
            &ChunkSpec {
                order,
                split_count,
                model_version,
                range: start..end,
            },
            serde_json::json!({"start": start, "end": end, "revision": revision, "content_revision": content_revision, "source": source.unwrap_or_default()}),
        )
        .await?;
        ids.push(id);
    }
    Ok(ids)
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReindexPreparation {
    Waiting,
    Ready(Vec<Uuid>),
    Published,
}

/// Starts or resumes a worker's snapshot, replacing any stale staging from the same job.
pub async fn prepare_worker_reindex(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    parent_id: Uuid,
) -> Result<ReindexPreparation, YorishiroError> {
    use crate::models::{
        _entities::entity_embeddings as vectors, _entities::entity_entities as entities,
        entity_embeddings, workspace_workspaces as workspaces,
    };
    use crate::workers::reindex::ReindexArgs;
    use sea_orm::QueryOrder;

    const CHUNK_SIZE: u64 = 64;
    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(&ctx.db, actor, Action::ReindexWorkspace).await?;
    let parent = lock_parent(&txn, workspace, parent_id).await?;
    if parent.job_name != ReindexArgs::JOB_NAME || !parent_is_open(&parent)? {
        return Err(YorishiroError::conflict(
            "parent is not an open workspace reindex job",
        ));
    }
    let revision = workspaces::embedding_revision(&txn, workspace).await?;
    workspaces::fence_embedding(&txn, workspace, revision).await?;
    let content = workspaces::embedding_content_revision(&txn, workspace).await?;
    let metadata = reindex_metadata(ctx, &txn, workspace).await?;
    let own = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::ParentJobId.eq(parent_id))
        .order_by_asc(Column::SplitOrder)
        .all(&txn)
        .await
        .internal()?;
    if let Some(first) = own.first() {
        let split = reindex_split(first)?;
        if split.revision == revision
            && split.content_revision == content
            && first.model_version == metadata.model
            && split.issued_for(&metadata.source)
        {
            let outcome = if !workspaces::embedding_reindexing(&txn, workspace).await?
                && own.iter().all(|chunk| chunk.completed_at.is_some())
            {
                ReindexPreparation::Published
            } else {
                ReindexPreparation::Ready(own.into_iter().map(|chunk| chunk.id).collect())
            };
            txn.commit().await.internal()?;
            return Ok(outcome);
        }
    }

    if another_reindex_owns_revision(&txn, workspace, parent_id, revision).await? {
        return Ok(ReindexPreparation::Waiting);
    }
    Entity::delete_many()
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::ParentJobId.eq(parent_id))
        .exec(&txn)
        .await
        .internal()?;
    let total = entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace))
        .filter(entities::Column::DeletedAt.is_null())
        .count(&txn)
        .await
        .internal()?;
    let next = workspaces::mark_reindex_started(&txn, workspace, revision).await?;
    let outcome = if total == 0 {
        vectors::Entity::delete_many()
            .filter(vectors::Column::WorkspaceId.eq(workspace))
            .exec(&txn)
            .await
            .internal()?;
        entity_embeddings::restamp_workspace_embedding(
            &txn,
            workspace,
            metadata.model,
            i32::try_from(metadata.dimensions).internal()?,
            &metadata.document_prefix,
            &metadata.source,
        )
        .await?;
        ReindexPreparation::Published
    } else {
        ReindexPreparation::Ready(
            issue_reindex_ranges(
                &txn,
                actor,
                &parent,
                &metadata.model,
                total,
                CHUNK_SIZE,
                (next, content, metadata.source.record()),
            )
            .await?,
        )
    };
    txn.commit().await.internal()?;
    Ok(outcome)
}

pub(super) async fn another_reindex_owns_revision(
    txn: &DatabaseTransaction,
    workspace: Uuid,
    parent_id: Uuid,
    revision: i64,
) -> Result<bool, YorishiroError> {
    use sea_orm::QueryTrait;

    let other_open = jobs::Entity::find()
        .select_only()
        .column(jobs::Column::Id)
        .filter(jobs::Column::WorkspaceId.eq(workspace))
        .filter(jobs::Column::Id.ne(parent_id))
        .filter(jobs::Column::Status.is_in(LifecycleStatus::IN_FLIGHT))
        .into_query();
    let first_chunks = Entity::find()
        .filter(Column::WorkspaceId.eq(workspace))
        .filter(Column::SplitOrder.eq(0))
        .filter(Column::ParentJobId.in_subquery(other_open))
        .all(txn)
        .await
        .internal()?;
    Ok(first_chunks
        .iter()
        .any(|chunk| reindex_split(chunk).is_ok_and(|split| split.revision == revision)))
}

pub(super) async fn chunk_entity_ids_in(
    txn: &DatabaseTransaction,
    chunk: &Model,
) -> Result<Vec<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_entities::{Column as EntityColumn, Entity as EntityRow};
    use crate::models::workspace_workspaces as workspaces;
    use sea_orm::QueryOrder;

    let split = reindex_split(chunk)?;
    workspaces::fence_embedding(txn, chunk.workspace_id, split.revision).await?;
    if workspaces::embedding_content_revision(txn, chunk.workspace_id).await?
        != split.content_revision
    {
        return Err(YorishiroError::conflict(
            "workspace entities changed since chunk issuance",
        ));
    }
    let size = split.end - split.start;
    let ids = EntityRow::find()
        .select_only()
        .column(EntityColumn::Id)
        .filter(EntityColumn::WorkspaceId.eq(chunk.workspace_id))
        .filter(EntityColumn::DeletedAt.is_null())
        .order_by_asc(EntityColumn::Id)
        .offset(split.start)
        .limit(size)
        .into_tuple()
        .all(txn)
        .await
        .internal()?;
    if u64::try_from(ids.len()).ok() != Some(size) {
        return Err(YorishiroError::conflict(
            "workspace no longer covers the chunk range",
        ));
    }
    Ok(ids)
}

#[derive(serde::Deserialize)]
pub(super) struct ReindexSplit {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) revision: i64,
    pub(super) content_revision: i64,
    /// The endpoint the chunk was issued for, empty for the deployment's; a chunk without it has an unknown one.
    source: Option<String>,
}

impl ReindexSplit {
    /// Whether the chunk's vectors may be published under `source`.
    pub(super) fn issued_for(&self, source: &crate::services::embedding::VectorSource) -> bool {
        self.source
            .as_deref()
            .is_some_and(|url| source.accepts((!url.is_empty()).then_some(url)))
    }
}

pub(super) fn reindex_split(chunk: &Model) -> Result<ReindexSplit, YorishiroError> {
    let split: ReindexSplit = serde_json::from_value(chunk.split.clone())
        .map_err(|_| YorishiroError::conflict("chunk has no valid reindex split"))?;
    if split.start >= split.end {
        return Err(YorishiroError::conflict(
            "reindex chunk has an empty or reversed range",
        ));
    }
    Ok(split)
}
