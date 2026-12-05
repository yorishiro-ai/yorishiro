//! Tenant-owned contributed compute nodes and their generation fence.

use chrono::{DateTime, FixedOffset, SubsecRound, TimeDelta};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    QueryFilter, QuerySelect, Set,
};
use uuid::Uuid;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::access_keys::AuthContext;
use crate::models::compute_nodes::{ActiveModel, Entity, Model};
use crate::models::iam::{access::run_tenant, policy::Action};

const LEASE: TimeDelta = TimeDelta::minutes(5);

crate::models::db_enum::db_enum! {
    #[derive(Clone, Copy)]
    pub enum NodeStatus {
        Active = "active",
        Stopped = "stopped",
        Removed = "removed",
    }
}

#[derive(Clone, Copy)]
pub struct NodeSession {
    pub id: Uuid,
    pub generation: i32,
}

impl From<&Model> for NodeSession {
    fn from(node: &Model) -> Self {
        Self {
            id: node.id,
            generation: node.generation,
        }
    }
}

/// Registers a node for the authenticated IAM user at the server's observation time.
pub async fn register_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    model_version: &str,
    capacity: i32,
    now: DateTime<FixedOffset>,
) -> Result<Model, YorishiroError> {
    validate_model(model_version)?;
    if capacity < 1 {
        return Err(invalid("capacity must be positive"));
    }
    run_tenant(db, actor, Action::RegisterComputeNode, async |txn| {
        ActiveModel {
            tenant_id: Set(actor.tenant_id),
            owner_user_id: Set(Some(actor.user_id.ok_or(YorishiroError::Unauthenticated)?)),
            model_version: Set(model_version.into()),
            capacity: Set(capacity),
            status: Set(NodeStatus::Active.as_db_str().into()),
            generation: Set(1),
            lease_until: Set(Some(lease_after(now)?)),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()
    })
    .await
}

/// Stops admission without shortening the lease of already claimed work.
pub async fn stop(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
) -> Result<Model, YorishiroError> {
    stop_admission(db, actor, session, NodeStatus::Stopped).await
}

/// Permanently stops admission while letting this generation finish within its existing lease.
pub(crate) async fn remove(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
) -> Result<Model, YorishiroError> {
    stop_admission(db, actor, session, NodeStatus::Removed).await
}

async fn stop_admission(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    status: NodeStatus,
) -> Result<Model, YorishiroError> {
    run_tenant(db, actor, Action::UpdateComputeNode, async |txn| {
        let node = lock_owned(txn, actor, session.id).await?;
        require_generation(&node, session)?;
        let status = status.as_db_str();
        if node.status == status {
            return Ok(node);
        }
        require_not_removed(&node)?;
        let mut active = ActiveModel::from(node);
        active.status = Set(status.into());
        active.update(txn).await.internal()
    })
    .await
}

/// Extends a live, active session without replacing its generation.
pub async fn renew_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    now: DateTime<FixedOffset>,
) -> Result<Model, YorishiroError> {
    run_tenant(db, actor, Action::UpdateComputeNode, async |txn| {
        let node = lock_owned(txn, actor, session.id).await?;
        require_generation(&node, session)?;
        if !is_live(&node, now) {
            return Err(conflict("node is stopped or its lease has expired"));
        }
        let until = std::cmp::max(node.lease_until, Some(lease_after(now)?));
        let mut active = ActiveModel::from(node);
        active.lease_until = Set(until);
        active.update(txn).await.internal()
    })
    .await
}

/// Rejoins a stopped or expired node under a new generation.
pub async fn rejoin_at(
    db: &DatabaseConnection,
    actor: &AuthContext,
    session: NodeSession,
    now: DateTime<FixedOffset>,
) -> Result<Model, YorishiroError> {
    run_tenant(db, actor, Action::UpdateComputeNode, async |txn| {
        let node = lock_owned(txn, actor, session.id).await?;
        require_generation(&node, session)?;
        require_not_removed(&node)?;
        if is_live(&node, now) {
            return Err(conflict("node already has a live session"));
        }
        let generation = node
            .generation
            .checked_add(1)
            .ok_or_else(|| conflict("node generation exhausted"))?;
        let mut active = ActiveModel::from(node);
        active.generation = Set(generation);
        active.status = Set(NodeStatus::Active.as_db_str().into());
        active.lease_until = Set(Some(lease_after(now)?));
        active.update(txn).await.internal()
    })
    .await
}

pub(super) async fn lock_owned(
    txn: &DatabaseTransaction,
    actor: &AuthContext,
    id: Uuid,
) -> Result<Model, YorishiroError> {
    use crate::models::_entities::compute_nodes::Column;
    let owner = actor.user_id.ok_or(YorishiroError::Unauthenticated)?;
    Entity::find_by_id(id)
        .filter(Column::TenantId.eq(actor.tenant_id))
        .filter(Column::OwnerUserId.eq(owner))
        .lock_exclusive()
        .one(txn)
        .await
        .internal()?
        .or_not_found("compute node was not found")
}

pub(super) fn is_live(node: &Model, now: DateTime<FixedOffset>) -> bool {
    node.status == NodeStatus::Active.as_db_str()
        && node.lease_until.is_some_and(|until| until > now)
}

fn require_generation(node: &Model, session: NodeSession) -> Result<(), YorishiroError> {
    if node.generation != session.generation {
        return Err(conflict("compute node session is stale"));
    }
    Ok(())
}

fn require_not_removed(node: &Model) -> Result<(), YorishiroError> {
    if node.status == NodeStatus::Removed.as_db_str() {
        return Err(conflict("compute node was removed"));
    }
    Ok(())
}

fn lease_after(now: DateTime<FixedOffset>) -> Result<DateTime<FixedOffset>, YorishiroError> {
    now.trunc_subsecs(6)
        .checked_add_signed(LEASE)
        .ok_or_else(|| invalid("node lease time is out of range"))
}

pub(super) fn validate_model(version: &str) -> Result<(), YorishiroError> {
    if version.is_empty()
        || version.len() > 255
        || version.trim() != version
        || version.contains(char::is_control)
    {
        return Err(invalid(
            "model version must be a nonempty identifier of at most 255 bytes",
        ));
    }
    Ok(())
}

pub(super) fn invalid(message: &str) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: Vec::new(),
        hint: String::new(),
    }
}

pub(super) fn conflict(message: &str) -> YorishiroError {
    YorishiroError::Conflict {
        message: message.into(),
    }
}
