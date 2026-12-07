//! Chunk issuance and admission: capacity.

use super::{
    Action, AuthContext, ChunkStatus, Column, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, DateTime, Entity, EntityTrait, FixedOffset, LifecycleStatus, OptionExt,
    PaginatorTrait, QueryFilter, QuerySelect, QueryTrait, ResultExt, Uuid, YorishiroError,
    compute_nodes, jobs, run_tenant,
};

pub(super) async fn has_capacity(
    txn: &DatabaseTransaction,
    node: &crate::models::compute_nodes::Model,
) -> Result<bool, YorishiroError> {
    let capacity = u64::try_from(node.capacity).internal()?;
    Ok(occupied_slots(txn, node).await? < capacity)
}

pub(super) async fn occupied_slots(
    txn: &impl ConnectionTrait,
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

pub(super) fn open_parent_ids() -> sea_orm::Select<jobs::Entity> {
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
        slots(txn, node, now).await
    })
    .await
}

/// Reads a node's slots for an operator, outside any tenant.
pub(crate) async fn inspect_node(
    db: &impl ConnectionTrait,
    node_id: Uuid,
    now: DateTime<FixedOffset>,
) -> Result<NodeAvailability, YorishiroError> {
    let node = crate::models::compute_nodes::Entity::find_by_id(node_id)
        .one(db)
        .await
        .internal()?
        .or_not_found("compute node was not found")?;
    slots(db, node, now).await
}

pub(super) async fn slots(
    db: &impl ConnectionTrait,
    node: crate::models::compute_nodes::Model,
    now: DateTime<FixedOffset>,
) -> Result<NodeAvailability, YorishiroError> {
    let occupied = if node.lease_until.is_some_and(|until| until > now) {
        occupied_slots(db, &node).await?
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
}
