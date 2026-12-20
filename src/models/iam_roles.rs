//! Immutable IAM role permissions and OIDC trust, scoped to a single tenant.

use jsonwebtoken::DecodingKey;
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, Condition, QueryOrder};

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::access_keys::Column as AccessKeyColumn;
use crate::models::access_keys::{self, AuthContext};
use crate::models::iam::access;
use crate::models::iam::policy::{Action, Policy};

pub(crate) use crate::models::_entities::iam_roles::{ActiveModel, Column, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created);

mod trust;

const DEFAULT_SESSION_SECONDS: u32 = 60 * 60;
/// AWS `MaxSessionDuration`: one hour to twelve hours.
const MAX_SESSION_SECONDS_RANGE: std::ops::RangeInclusive<u32> =
    DEFAULT_SESSION_SECONDS..=12 * 60 * 60;

impl Model {
    /// Whether the tenant owns this role.
    pub(crate) async fn exists(
        conn: &impl ConnectionTrait,
        tenant_id: Uuid,
        role_id: Uuid,
    ) -> Result<bool, YorishiroError> {
        Ok(Entity::find_by_id(role_id)
            .filter(Column::TenantId.eq(tenant_id))
            .one(conn)
            .await
            .internal()?
            .is_some())
    }

    pub(crate) async fn create_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
        assume_role_policy: serde_json::Value,
        public_key_pem: String,
        permission_policy: String,
        session_seconds: Option<u32>,
    ) -> Result<Self, YorishiroError> {
        if session_seconds.is_some_and(|seconds| !MAX_SESSION_SECONDS_RANGE.contains(&seconds)) {
            return Err(invalid(&format!(
                "session_seconds must be between {} and {}",
                MAX_SESSION_SECONDS_RANGE.start(),
                MAX_SESSION_SECONDS_RANGE.end()
            )));
        }
        trust::TrustPolicy::from_value(&assume_role_policy)?.validate()?;
        let txn = access::begin_tenant(db, actor, Action::CreateRole).await?;
        if public_key_pem.len() > 8192
            || !public_key_pem
                .trim()
                .starts_with("-----BEGIN PUBLIC KEY-----")
            || !public_key_pem.trim().ends_with("-----END PUBLIC KEY-----")
            || public_key_pem.matches("-----BEGIN ").count() != 1
            || DecodingKey::from_rsa_pem(public_key_pem.as_bytes()).is_err()
        {
            return Err(invalid("public_key_pem must contain an RSA public key"));
        }
        let tenant_id = actor.tenant_id;
        let mut workspaces = std::collections::HashSet::new();
        for id in Policy::workspace_ids(&permission_policy)? {
            access::require_tenant_workspace(&txn, tenant_id, id).await?;
            workspaces.insert(id);
        }
        Policy::parse(&permission_policy, tenant_id, |tenant, workspace| {
            tenant == tenant_id && workspaces.contains(&workspace)
        })?;
        let role = ActiveModel {
            tenant_id: Set(tenant_id),
            assume_role_policy: Set(Some(assume_role_policy)),
            public_key_pem: Set(public_key_pem),
            policy: Set(permission_policy),
            session_seconds: Set(session_seconds.map(i32::try_from).transpose().internal()?),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .internal()?;
        txn.commit().await.internal()?;
        Ok(role)
    }

    pub(crate) async fn list_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
    ) -> Result<Vec<Self>, YorishiroError> {
        let txn = access::begin_tenant(db, actor, Action::ListRoles).await?;
        Entity::find()
            .filter(Column::TenantId.eq(actor.tenant_id))
            .order_by_asc(Column::Id)
            .all(&txn)
            .await
            .internal()
    }

    pub(crate) async fn delete_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
        id: Uuid,
    ) -> Result<(), YorishiroError> {
        let txn = access::begin_tenant(db, actor, Action::DeleteRole).await?;
        let deleted = Entity::delete_by_id(id)
            .filter(Column::TenantId.eq(actor.tenant_id))
            .exec(&txn)
            .await
            .internal()?;
        if deleted.rows_affected == 0 {
            return Err(YorishiroError::not_found("IAM role was not found"));
        }
        access_keys::Entity::revoke_matching(
            &txn,
            Condition::all()
                .add(AccessKeyColumn::TenantId.eq(actor.tenant_id))
                .add(AccessKeyColumn::RoleId.eq(id)),
        )
        .await?;
        txn.commit().await.internal()
    }
}

fn invalid(message: &str) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: Vec::new(),
        hint: "provide an OIDC trust policy and a tenant-local IAM policy".into(),
    }
}
