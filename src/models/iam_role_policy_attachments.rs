//! IAM model for attaching policies to roles.

use crate::error::OptionExt;
pub(crate) use crate::models::_entities::iam_role_policy_attachments::{
    ActiveModel, Column, Entity, Model,
};
use sea_orm::{ActiveValue::Set, QueryFilter, QueryOrder, QuerySelect, entity::prelude::*};

use crate::error::{ResultExt, YorishiroError};

crate::models::stamped::stamped_behavior!(id, created);

impl Model {
    pub(crate) async fn list_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        role_id: Uuid,
        params: crate::models::pagination::ListParams,
    ) -> Result<Vec<crate::dtos::policies::AttachedPolicyRecord>, YorishiroError> {
        use crate::models::iam::policy::Action;
        crate::models::iam::access::run_tenant(
            db,
            actor,
            Action::ListAttachedRolePolicies,
            async |txn| {
                if !crate::models::iam_roles::Model::exists(txn, actor.tenant_id, role_id).await? {
                    return Err(YorishiroError::not_found("role was not found"));
                }
                let ids = Entity::find()
                    .filter(Column::TenantId.eq(actor.tenant_id))
                    .filter(Column::RoleId.eq(role_id))
                    .order_by_asc(Column::Id)
                    .limit(params.limit())
                    .offset(params.offset())
                    .all(txn)
                    .await
                    .internal()?
                    .into_iter()
                    .map(|row| row.policy_id)
                    .collect();
                crate::models::iam_policies::Model::attached(txn, actor.tenant_id, ids).await
            },
        )
        .await
    }

    pub(crate) async fn add_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        role_id: Uuid,
        policy_id: Uuid,
    ) -> Result<(), YorishiroError> {
        crate::models::iam::access::run_tenant(
            db,
            actor,
            crate::models::iam::policy::Action::AttachRolePolicy,
            async |txn| {
                let policy =
                    crate::models::iam_policies::Model::find(txn, actor.tenant_id, policy_id)
                        .await?
                        .or_not_found("role or IAM policy was not found")?;
                if policy.is_administrator_access() {
                    crate::models::iam::access::require_administrator(txn, actor).await?;
                }
                Self::add(txn, actor.tenant_id, role_id, policy_id).await?;
                crate::models::api_events::record(
                    actor,
                    crate::models::iam::policy::Action::AttachRolePolicy,
                    &serde_json::json!({"role_id": role_id, "policy_id": policy_id}),
                )?;
                Ok(())
            },
        )
        .await
    }

    pub(crate) async fn remove_as(
        db: &DatabaseConnection,
        actor: &crate::models::access_keys::AuthContext,
        role_id: Uuid,
        policy_id: Uuid,
    ) -> Result<(), YorishiroError> {
        use crate::models::iam::policy::Action;
        crate::models::iam::access::run_tenant(db, actor, Action::DetachRolePolicy, async |txn| {
            crate::models::iam_policies::Model::find(txn, actor.tenant_id, policy_id)
                .await?
                .or_not_found("role policy attachment was not found")?;
            if !Self::remove(txn, actor.tenant_id, role_id, policy_id).await? {
                return Err(YorishiroError::not_found(
                    "role policy attachment was not found",
                ));
            }
            crate::models::api_events::record(
                actor,
                Action::DetachRolePolicy,
                &serde_json::json!({"role_id": role_id, "policy_id": policy_id}),
            )?;
            Ok(())
        })
        .await
    }

    pub(crate) async fn add(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        role_id: Uuid,
        policy_id: Uuid,
    ) -> Result<Self, YorishiroError> {
        crate::db::lock_tenant_membership(txn, tenant_id)
            .await
            .internal()?;
        let attached = Entity::find()
            .filter(Column::TenantId.eq(tenant_id))
            .filter(Column::RoleId.eq(role_id))
            .count(txn)
            .await
            .internal()?;
        let limit = crate::models::iam::MAX_MANAGED_POLICY_ATTACHMENTS;
        if attached >= limit {
            return Err(YorishiroError::Conflict {
                message: format!("a role can have at most {limit} managed policies attached"),
            });
        }
        if !crate::models::iam_roles::Model::exists(txn, tenant_id, role_id).await?
            || crate::models::iam_policies::Model::find(txn, tenant_id, policy_id)
                .await?
                .is_none()
        {
            return Err(YorishiroError::not_found(
                "role or IAM policy was not found",
            ));
        }
        ActiveModel {
            tenant_id: Set(tenant_id),
            role_id: Set(role_id),
            policy_id: Set(policy_id),
            ..Default::default()
        }
        .insert(txn)
        .await
        .map_err(|error| {
            YorishiroError::conflict_on_unique(error, "policy is already attached to this role")
        })
    }

    pub(crate) async fn remove(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        role_id: Uuid,
        policy_id: Uuid,
    ) -> Result<bool, YorishiroError> {
        crate::db::lock_tenant_membership(txn, tenant_id)
            .await
            .internal()?;
        Ok(Entity::delete_many()
            .filter(Column::TenantId.eq(tenant_id))
            .filter(Column::RoleId.eq(role_id))
            .filter(Column::PolicyId.eq(policy_id))
            .exec(txn)
            .await
            .internal()?
            .rows_affected
            != 0)
    }
}
