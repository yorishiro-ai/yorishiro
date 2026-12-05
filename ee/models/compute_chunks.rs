//! Durable chunk issuance and admission for contributed compute.

use chrono::{DateTime, FixedOffset};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    PaginatorTrait, QueryFilter, QuerySelect, QueryTrait, Set,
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
    compute_nodes::{self, NodeSession, conflict, invalid},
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

const MAX_REINDEX_NODE_ATTEMPTS: i32 = 3;

fn permits_node_attempt(chunk: &Model, node_id: Uuid) -> bool {
    !is_reindex(chunk)
        || (chunk.claim_attempt < MAX_REINDEX_NODE_ATTEMPTS
            && (chunk.status != ChunkStatus::Failed.as_db_str()
                || chunk.claimed_node_id != Some(node_id)))
}

pub struct ChunkSpec<'a> {
    pub order: i32,
    pub split_count: i32,
    pub model_version: &'a str,
    pub range: std::ops::Range<i64>,
}

/// Issues a stable chunk ID for a fixed parent, model and input range.
pub async fn issue(
    db: &DatabaseConnection,
    actor: &AuthContext,
    parent_job_id: Uuid,
    split: ChunkSpec<'_>,
) -> Result<Uuid, YorishiroError> {
    compute_nodes::validate_model(split.model_version)?;
    if split.order < 0
        || split.order >= split.split_count
        || split.range.start < 0
        || split.range.is_empty()
    {
        return Err(invalid("chunk split order or input range is invalid"));
    }
    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(db, actor, Action::CreateComputeChunk).await?;
    let parent = lock_parent(&txn, workspace, parent_job_id).await?;
    let range = serde_json::json!({"start": split.range.start, "end": split.range.end});
    let id = issue_split(&txn, actor, &parent, &split, range).await?;
    txn.commit().await.internal()?;
    Ok(id)
}

async fn issue_split(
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
            return Err(conflict("chunk already records a different split"));
        }
        row.id
    } else {
        if !parent_is_open(parent)? {
            return Err(conflict("parent job no longer admits work"));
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

/// Issues every chunk of one reindex, covering `total` entities in ID order, `chunk_size` entities per chunk.
///
/// The entire split is issued against one workspace revision, or none of it is issued.
pub async fn issue_reindex(
    db: &DatabaseConnection,
    actor: &AuthContext,
    parent_job_id: Uuid,
    model_version: &str,
    total: i64,
    chunk_size: i64,
) -> Result<Vec<Uuid>, YorishiroError> {
    use crate::models::_entities::entity_entities as entities;
    use crate::models::workspace_workspaces as workspaces;

    compute_nodes::validate_model(model_version)?;
    if total < 0 || chunk_size < 1 {
        return Err(invalid("reindex size and chunk size must be positive"));
    }
    let (unsigned_total, unsigned_size) = (total.unsigned_abs(), chunk_size.unsigned_abs());
    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(db, actor, Action::CreateComputeChunk).await?;
    let parent = lock_parent(&txn, workspace, parent_job_id).await?;
    let revision = workspaces::embedding_revision(&txn, workspace).await?;
    workspaces::fence_embedding(&txn, workspace, revision).await?;
    let content_revision = workspaces::embedding_content_revision(&txn, workspace).await?;
    let current_total = entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace))
        .count(&txn)
        .await
        .internal()?;
    if current_total != unsigned_total {
        return Err(conflict(
            "workspace entity count changed before chunk issuance",
        ));
    }
    let ids = issue_reindex_ranges(
        &txn,
        actor,
        &parent,
        model_version,
        unsigned_total,
        unsigned_size,
        (revision, content_revision),
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(ids)
}

async fn issue_reindex_ranges(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    parent: &jobs::Model,
    model_version: &str,
    total: u64,
    chunk_size: u64,
    (revision, content_revision): (i64, i64),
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
            serde_json::json!({"start": start, "end": end, "revision": revision, "content_revision": content_revision}),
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
        return Err(conflict("parent is not an open workspace reindex job"));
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
                (next, content),
            )
            .await?,
        )
    };
    txn.commit().await.internal()?;
    Ok(outcome)
}

async fn another_reindex_owns_revision(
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
        .filter(jobs::Column::Status.is_in([
            LifecycleStatus::Queued.as_db_str(),
            LifecycleStatus::Running.as_db_str(),
            LifecycleStatus::Retrying.as_db_str(),
        ]))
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

/// The entities a reindex chunk covers: the workspace's entities in ID order, from the chunk's start to its end.
pub async fn chunk_entity_ids(
    db: &DatabaseConnection,
    chunk: &Model,
) -> Result<Vec<Uuid>, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    let ids = chunk_entity_ids_in(&txn, chunk).await?;
    txn.commit().await.internal()?;
    Ok(ids)
}

async fn chunk_entity_ids_in(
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
        return Err(conflict("workspace entities changed since chunk issuance"));
    }
    let size = split.end - split.start;
    let ids = EntityRow::find()
        .select_only()
        .column(EntityColumn::Id)
        .filter(EntityColumn::WorkspaceId.eq(chunk.workspace_id))
        .order_by_asc(EntityColumn::Id)
        .offset(split.start)
        .limit(size)
        .into_tuple()
        .all(txn)
        .await
        .internal()?;
    if u64::try_from(ids.len()).ok() != Some(size) {
        return Err(conflict("workspace no longer covers the chunk range"));
    }
    Ok(ids)
}

#[derive(serde::Deserialize)]
struct ReindexSplit {
    start: u64,
    end: u64,
    revision: i64,
    content_revision: i64,
}

fn reindex_split(chunk: &Model) -> Result<ReindexSplit, YorishiroError> {
    let split: ReindexSplit = serde_json::from_value(chunk.split.clone())
        .map_err(|_| conflict("chunk has no valid reindex split"))?;
    if split.start >= split.end {
        return Err(conflict("reindex chunk has an empty or reversed range"));
    }
    Ok(split)
}

#[derive(Debug)]
pub struct Claim {
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub model_version: String,
    pub split: Value,
    pub reindex_inputs: Option<Vec<ReindexInput>>,
}

#[derive(PartialEq, Eq)]
pub struct ReindexInput {
    pub entity_id: Uuid,
    pub sync_token: String,
    /// Unprefixed document text. The model's document provider applies its configured prefix.
    pub text: String,
}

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

async fn load_reindex_inputs(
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

/// Claims a pending chunk or replaces an unfinished claim whose node session is no longer valid.
pub async fn claim_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    now: DateTime<FixedOffset>,
) -> Result<Option<Claim>, YorishiroError> {
    let workspace = actor.require_workspace()?;
    let txn = workspace_transaction(db, actor, Action::ClaimComputeChunk).await?;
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
        .or_not_found("compute chunk was not found")?;
    if chunk.model_version != node.model_version || chunk.completed_at.is_some() {
        return Ok(None);
    }
    let parent = lock_parent(&txn, workspace, chunk.parent_job_id).await?;
    if !parent_is_open(&parent)? || !claim_is_available(&txn, &chunk, now).await? {
        return Ok(None);
    }
    if !permits_node_attempt(&chunk, node.id) || !has_capacity(&txn, &node).await? {
        return Ok(None);
    }
    let Some(attempt) = admit(&txn, &chunk, session, now).await? else {
        return Ok(None);
    };
    let reindex_inputs = if is_reindex(&chunk) {
        Some(load_reindex_inputs(&txn, &chunk).await?)
    } else {
        None
    };
    txn.commit().await.internal()?;
    Ok(Some(Claim {
        chunk_id,
        attempt,
        model_version: chunk.model_version,
        split: chunk.split,
        reindex_inputs,
    }))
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
            if is_reindex(&chunk)
                && permits_node_attempt(&chunk, node.id)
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
        .filter(is_reindex)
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
        return Err(conflict(
            "workspace embedding model changed since chunk issuance",
        ));
    }
    let inputs = load_reindex_inputs(&txn, &chunk).await?;
    if metadata.model == SYNTHETIC_REINDEX_MODEL
        && (ctx.shared_store.get::<SyntheticReindexVerifier>().is_none()
            || !is_synthetic_fixture(&inputs, &metadata))
    {
        return Ok(None);
    }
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

async fn reserve_reindex_tokens(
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

    use super::compute_daily_token_usage::{Reservation, reserve};

    let Some(limit) = ctx
        .shared_store
        .get::<DailyTokenLimits>()
        .and_then(|limits| limits.for_tenant(chunk.tenant_id))
    else {
        return Ok(true);
    };
    let provider = if super::workspace_embedding_keys::metadata(txn, chunk.workspace_id)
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

async fn has_capacity(
    txn: &DatabaseTransaction,
    node: &crate::models::compute_nodes::Model,
) -> Result<bool, YorishiroError> {
    let capacity = u64::try_from(node.capacity).internal()?;
    Ok(occupied_slots(txn, node).await? < capacity)
}

async fn occupied_slots(
    txn: &DatabaseTransaction,
    node: &crate::models::compute_nodes::Model,
) -> Result<u64, YorishiroError> {
    // Use the identity transaction to count this node's claims across tenant workspaces.
    Entity::find()
        .filter(Column::TenantId.eq(node.tenant_id))
        .filter(Column::ClaimedNodeId.eq(node.id))
        .filter(Column::ClaimGeneration.eq(node.generation))
        .filter(Column::Status.eq(ChunkStatus::Claimed.as_db_str()))
        .filter(Column::CompletedAt.is_null())
        .filter(Column::ParentJobId.in_subquery(open_parent_ids().into_query()))
        .count(txn)
        .await
        .internal()
}

fn open_parent_ids() -> sea_orm::Select<jobs::Entity> {
    jobs::Entity::find()
        .select_only()
        .column(jobs::Column::Id)
        .filter(jobs::Column::Status.is_in([
            LifecycleStatus::Queued.as_db_str(),
            LifecycleStatus::Running.as_db_str(),
            LifecycleStatus::Retrying.as_db_str(),
        ]))
}

pub(crate) struct NodeAvailability {
    pub node: crate::models::compute_nodes::Model,
    pub occupied: u64,
    pub available: u64,
}

pub(crate) async fn node_availability(
    db: &DatabaseConnection,
    actor: &AuthContext,
    node_id: Uuid,
    now: DateTime<FixedOffset>,
) -> Result<NodeAvailability, YorishiroError> {
    run_tenant(db, actor, Action::GetComputeNode, async |txn| {
        let node = compute_nodes::lock_owned(txn, actor, node_id).await?;
        let occupied = if node.lease_until.is_some_and(|until| until > now) {
            occupied_slots(txn, &node).await?
        } else {
            0
        };
        let available = if compute_nodes::is_live(&node, now) {
            u64::try_from(node.capacity)
                .internal()?
                .saturating_sub(occupied)
        } else {
            0
        };
        Ok(NodeAvailability {
            node,
            occupied,
            available,
        })
    })
    .await
}

/// Lets trusted tenant-private workers complete a chunk when contributed compute cannot take it.
///
/// Only a process started with the tenant's embedding worker tag can execute the fallback.
/// When nobody serves that target, nothing changes the chunk and it stays available for a later claim.
/// The callback must compute from the stored split and apply its result in the supplied transaction.
pub async fn try_fallback_at(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    chunk_id: Uuid,
    now: DateTime<FixedOffset>,
    perform: impl AsyncFnOnce(&DatabaseTransaction, &Model) -> Result<(), YorishiroError>,
) -> Result<bool, YorishiroError> {
    if !serves_fallback(ctx, actor)? {
        return Ok(false);
    }
    let txn = workspace_transaction(&ctx.db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = fallback_candidate(&txn, actor, chunk_id, now).await? else {
        return Ok(false);
    };
    if is_reindex(&chunk) {
        return Err(invalid("reindex completion requires staged vectors"));
    }
    if !mark_fallback_completed(&txn, &chunk, now).await? {
        return Ok(false);
    }
    perform(&txn, &chunk).await?;
    txn.commit().await.internal()?;
    Ok(true)
}

fn serves_fallback(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
) -> Result<bool, YorishiroError> {
    let settings = ctx
        .config
        .settings::<crate::data::settings::Settings>()
        .internal()?;
    Ok(settings.serves_worker_queue(&WorkerTarget::Tenant(actor.tenant_id).tag()))
}

async fn fallback_candidate(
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

async fn mark_fallback_completed(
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
        return Err(conflict(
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
    if !mark_fallback_completed(&txn, &chunk, completed_at).await? {
        return Ok(false);
    }
    stage_vectors(&txn, &chunk, current, &vectors, provider.dimensions()).await?;
    super::compute_daily_token_usage::settle(&txn, chunk.tenant_id, chunk.id).await?;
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

async fn claim_is_available(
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

/// Records completion of the current attempt once, without storing or applying a result.
/// A stopped node can finish its existing attempt until its lease expires.
pub async fn complete_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    let txn = workspace_transaction(db, actor, Action::CompleteComputeChunk).await?;
    let completed = mark_completed(&txn, actor, session, chunk_id, attempt, now).await?;
    if completed.as_ref().is_some_and(is_reindex) {
        return Err(invalid("reindex completion requires staged vectors"));
    }
    txn.commit().await.internal()?;
    Ok(completed.is_some())
}

pub struct SubmittedEmbedding<'a> {
    pub chunk_id: Uuid,
    pub attempt: i32,
    pub vector: &'a [f32],
}

/// Verifies a submitted embedding against a trusted recomputation for the stored chunk.
///
/// Both callbacks run inside the completion transaction.
/// They must use the stored model and split, resolve the same immutable input, and keep application writes in this transaction.
pub async fn complete_verified_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    submitted: SubmittedEmbedding<'_>,
    now: DateTime<FixedOffset>,
    recompute: impl AsyncFnOnce(&DatabaseTransaction, &Model) -> Result<Vec<f32>, YorishiroError>,
    apply: impl AsyncFnOnce(&DatabaseTransaction, &Model, Vec<f32>) -> Result<(), YorishiroError>,
) -> Result<bool, YorishiroError> {
    use crate::models::entity_embeddings::validate_vector;

    let txn = workspace_transaction(db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = mark_completed(
        &txn,
        actor,
        session,
        submitted.chunk_id,
        submitted.attempt,
        now,
    )
    .await?
    else {
        return Ok(false);
    };
    if is_reindex(&chunk) {
        return Err(invalid("reindex completion requires staged vectors"));
    }
    let expected = recompute(&txn, &chunk).await?;
    validate_vector(&expected, expected.len())?;
    validate_vector(submitted.vector, expected.len())?;
    if submitted.vector != expected.as_slice() {
        return Err(invalid("embedding does not match the trusted result"));
    }
    apply(&txn, &chunk, expected).await?;
    txn.commit().await.internal()?;
    Ok(true)
}

fn is_reindex(chunk: &Model) -> bool {
    chunk.split.get("revision").is_some()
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

/// Reserved for the synthetic verification probe. No deployment registers a verifier by default.
pub const SYNTHETIC_REINDEX_MODEL: &str = "synthetic-wasm-reindex-v1";
pub const SYNTHETIC_REINDEX_TEXT: &str = "title: A note about a green bicycle.";

#[derive(Clone)]
pub struct SyntheticReindexVerifier(
    pub std::sync::Arc<dyn crate::services::embedding::EmbeddingProvider>,
);

fn is_synthetic_fixture(
    inputs: &[ReindexInput],
    metadata: &crate::services::embedding::EmbeddingMetadata,
) -> bool {
    metadata.document_prefix == "document: "
        && matches!(inputs, [input] if input.text == SYNTHETIC_REINDEX_TEXT)
}

pub(crate) async fn submit_reindex(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    session: NodeSession,
    submitted: ReindexSubmission<'_>,
) -> Result<bool, YorishiroError> {
    use crate::data::time::{database_instant, now};
    use crate::services::embedding::EmbedKind;

    if submitted.model != SYNTHETIC_REINDEX_MODEL {
        return stage_reindex_at(ctx, actor, session, submitted, database_instant(now())).await;
    }
    let verifier = ctx
        .shared_store
        .get::<SyntheticReindexVerifier>()
        .or_not_found("synthetic reindex verification is disabled")?;
    stage_verified_reindex(ctx, actor, session, submitted, async |metadata, inputs| {
        if !is_synthetic_fixture(inputs, metadata)
            || metadata.model != verifier.0.model_name()
            || metadata.dimensions != verifier.0.dimensions()
            || metadata.document_prefix != verifier.0.document_prefix()
        {
            return Err(invalid(
                "reindex input does not match the synthetic fixture",
            ));
        }
        Ok(vec![
            verifier
                .0
                .embed_as(EmbedKind::Document, SYNTHETIC_REINDEX_TEXT)
                .await?,
        ])
    })
    .await
}

/// Stages a trusted tenant node's vectors and completes its attempt in one transaction.
pub async fn stage_reindex_at(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    session: NodeSession,
    submitted: ReindexSubmission<'_>,
    now: DateTime<FixedOffset>,
) -> Result<bool, YorishiroError> {
    if submitted.model == SYNTHETIC_REINDEX_MODEL {
        return Err(invalid("synthetic reindex results require verification"));
    }
    let txn = workspace_transaction(&ctx.db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = mark_completed(
        &txn,
        actor,
        session,
        submitted.chunk_id,
        submitted.attempt,
        now,
    )
    .await?
    else {
        return Ok(false);
    };
    let (inputs, metadata) = reindex_completion_inputs(ctx, &txn, &chunk, submitted.model).await?;
    stage_vectors(&txn, &chunk, inputs, submitted.vectors, metadata.dimensions).await?;
    super::compute_daily_token_usage::settle(&txn, chunk.tenant_id, chunk.id).await?;
    txn.commit().await.internal()?;
    Ok(true)
}

/// Recomputes outside database locks and stages only the trusted vectors after rechecking the attempt and input.
pub async fn stage_verified_reindex(
    ctx: &loco_rs::app::AppContext,
    actor: &AuthContext,
    session: NodeSession,
    submitted: ReindexSubmission<'_>,
    recompute: impl AsyncFnOnce(
        &crate::services::embedding::EmbeddingMetadata,
        &[ReindexInput],
    ) -> Result<Vec<Vec<f32>>, YorishiroError>,
) -> Result<bool, YorishiroError> {
    use crate::data::time::{database_instant, now};

    let txn = workspace_transaction(&ctx.db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = lock_node_attempt(
        &txn,
        actor,
        session,
        submitted.chunk_id,
        submitted.attempt,
        database_instant(now()),
    )
    .await?
    else {
        return Ok(false);
    };
    let (inputs, metadata) = reindex_completion_inputs(ctx, &txn, &chunk, submitted.model).await?;
    txn.commit().await.internal()?;

    let reported = ordered_vectors(&inputs, submitted.vectors, metadata.dimensions)?;
    let expected = recompute(&metadata, &inputs).await?;
    let verified = verify_vectors(&inputs, &reported, &expected, &metadata)?;

    let txn = workspace_transaction(&ctx.db, actor, Action::CompleteComputeChunk).await?;
    let Some(chunk) = mark_completed(
        &txn,
        actor,
        session,
        submitted.chunk_id,
        submitted.attempt,
        database_instant(now()),
    )
    .await?
    else {
        return Ok(false);
    };
    let (current, current_metadata) =
        reindex_completion_inputs(ctx, &txn, &chunk, submitted.model).await?;
    if inputs != current || metadata != current_metadata {
        return Err(conflict("reindex inputs changed during verification"));
    }
    stage_vectors(&txn, &chunk, current, &verified, metadata.dimensions).await?;
    super::compute_daily_token_usage::settle(&txn, chunk.tenant_id, chunk.id).await?;
    txn.commit().await.internal()?;
    Ok(true)
}

async fn reindex_completion_inputs(
    ctx: &loco_rs::app::AppContext,
    txn: &DatabaseTransaction,
    chunk: &Model,
    model: &str,
) -> Result<
    (
        Vec<ReindexInput>,
        crate::services::embedding::EmbeddingMetadata,
    ),
    YorishiroError,
> {
    let inputs = load_reindex_inputs(txn, chunk).await?;
    let metadata = reindex_metadata(ctx, txn, chunk.workspace_id).await?;
    if model != chunk.model_version || metadata.model != chunk.model_version {
        return Err(invalid("embedding model does not match the reindex chunk"));
    }
    Ok((inputs, metadata))
}

fn verify_vectors<'a>(
    inputs: &'a [ReindexInput],
    reported: &[&[f32]],
    expected: &'a [Vec<f32>],
    metadata: &crate::services::embedding::EmbeddingMetadata,
) -> Result<Vec<ReindexVector<'a>>, YorishiroError> {
    if expected.len() != inputs.len() {
        return Err(invalid(
            "trusted recomputation returned the wrong number of vectors",
        ));
    }
    inputs
        .iter()
        .zip(reported)
        .zip(expected)
        .map(|((input, reported), expected)| {
            crate::models::entity_embeddings::validate_vector(expected, metadata.dimensions)?;
            // The measured tolerance applies only to the synthetic WASM probe.
            let matches = if metadata.model == SYNTHETIC_REINDEX_MODEL {
                reported
                    .iter()
                    .zip(expected)
                    .all(|(a, b)| (a - b).abs() <= 1e-6)
            } else {
                *reported == expected.as_slice()
            };
            if !matches {
                return Err(invalid("embedding does not match the trusted result"));
            }
            Ok(ReindexVector {
                entity_id: input.entity_id,
                sync_token: &input.sync_token,
                vector: expected,
            })
        })
        .collect()
}

fn ordered_vectors<'a>(
    inputs: &[ReindexInput],
    vectors: &[ReindexVector<'a>],
    dimensions: usize,
) -> Result<Vec<&'a [f32]>, YorishiroError> {
    use std::collections::HashMap;

    let supplied: HashMap<_, _> = vectors.iter().map(|row| (row.entity_id, row)).collect();
    if supplied.len() != vectors.len() || supplied.len() != inputs.len() {
        return Err(invalid(
            "reindex result must cover each embedding input exactly once",
        ));
    }
    inputs
        .iter()
        .map(|input| {
            let row = supplied
                .get(&input.entity_id)
                .ok_or_else(|| invalid("reindex result is missing an entity"))?;
            if row.sync_token != input.sync_token {
                return Err(conflict("entity changed since its vector was computed"));
            }
            crate::models::entity_embeddings::validate_vector(row.vector, dimensions)?;
            Ok(row.vector)
        })
        .collect()
}

async fn reindex_metadata(
    ctx: &loco_rs::app::AppContext,
    txn: &DatabaseTransaction,
    workspace: Uuid,
) -> Result<crate::services::embedding::EmbeddingMetadata, YorishiroError> {
    use std::sync::Arc;

    use crate::services::embedding::{EmbeddingMetadata, EmbeddingProvider};

    if let Some(metadata) = super::workspace_embedding_keys::metadata(txn, workspace).await? {
        return Ok(metadata);
    }
    let provider = ctx
        .shared_store
        .get::<Arc<dyn EmbeddingProvider>>()
        .or_not_found("workspace embedding provider is not configured")?;
    Ok(EmbeddingMetadata {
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

    let first_split = reindex_split(first)?;
    workspaces::fence_embedding(&txn, workspace, first_split.revision).await?;
    if workspaces::embedding_content_revision(&txn, workspace).await?
        != first_split.content_revision
    {
        return Err(conflict("workspace entities changed since chunk issuance"));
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
            || split.start != end
        {
            return Err(conflict(
                "completed chunks do not cover one reindex snapshot",
            ));
        }
        end = split.end;
    }
    let total = entities::Entity::find()
        .filter(entities::Column::WorkspaceId.eq(workspace))
        .count(&txn)
        .await
        .internal()?;
    if end != total {
        return Err(conflict("completed chunks do not cover the workspace"));
    }
    copy_staged_vectors(&txn, actor.tenant_id, workspace, parent_id).await?;
    entity_embeddings::restamp_workspace_embedding(
        &txn,
        workspace,
        metadata.model,
        i32::try_from(metadata.dimensions).internal()?,
        &metadata.document_prefix,
    )
    .await?;
    txn.commit().await.internal()?;
    Ok(true)
}

async fn copy_staged_vectors(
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

    let scope = results::Entity::find()
        .filter(results::Column::TenantId.eq(tenant))
        .filter(results::Column::WorkspaceId.eq(workspace))
        .filter(
            results::Column::ChunkId.in_subquery(
                Entity::find()
                    .select_only()
                    .column(Column::Id)
                    .filter(Column::ParentJobId.eq(parent_id))
                    .filter(Column::TenantId.eq(tenant))
                    .filter(Column::WorkspaceId.eq(workspace))
                    .into_query(),
            ),
        );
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
        return Err(conflict("an entity changed since its vector was staged"));
    }
    Ok(())
}

async fn stage_vectors(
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
            return Err(conflict("entity changed since its vector was computed"));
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

async fn mark_completed(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
) -> Result<Option<Model>, YorishiroError> {
    finish_node_attempt(
        txn,
        actor,
        session,
        chunk_id,
        attempt,
        now,
        AttemptOutcome::Completed,
    )
    .await
}

enum AttemptOutcome {
    Completed,
    Failed,
}

async fn finish_node_attempt(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
    outcome: AttemptOutcome,
) -> Result<Option<Model>, YorishiroError> {
    use sea_orm::sea_query::Expr;

    let Some(chunk) = lock_node_attempt(txn, actor, session, chunk_id, attempt, now).await? else {
        return Ok(None);
    };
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
        .filter(Column::WorkspaceId.eq(chunk.workspace_id))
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

async fn lock_node_attempt(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    session: NodeSession,
    chunk_id: Uuid,
    attempt: i32,
    now: DateTime<FixedOffset>,
) -> Result<Option<Model>, YorishiroError> {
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
    Ok((parent_is_open(&parent)?
        && chunk.status == ChunkStatus::Claimed.as_db_str()
        && chunk.claimed_node_id == Some(session.id)
        && chunk.claim_generation == session.generation
        && chunk.claim_attempt == attempt
        && chunk.completed_at.is_none())
    .then_some(chunk))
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
        .ok_or_else(|| conflict("chunk attempt exhausted"))?;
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
