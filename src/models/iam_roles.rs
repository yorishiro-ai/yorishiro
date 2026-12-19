//! Immutable IAM role permissions and OIDC trust, scoped to a single tenant.

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue::Set, Condition, DatabaseTransaction, QueryOrder};

use crate::error::{ResultExt, YorishiroError};
use crate::models::_entities::access_keys::Column as AccessKeyColumn;
use crate::models::access_keys::{self, AuthContext};
use crate::models::iam::access;
use crate::models::iam::policy::{Action, Policy};

pub(crate) use crate::models::_entities::iam_roles::{ActiveModel, Column, Entity, Model};

crate::models::stamped::stamped_behavior!(id, created);

pub(crate) struct Trust {
    pub issuer: String,
    pub audience: String,
    pub subject: String,
    pub public_key_pem: String,
}

const DEFAULT_SESSION_SECONDS: u32 = 3600;
/// AWS `MaxSessionDuration`: one hour to twelve hours.
const MAX_SESSION_SECONDS_RANGE: std::ops::RangeInclusive<u32> = 3600..=43_200;
/// The longest remaining validity an assertion may have when it is exchanged.
const MAX_ASSERTION_SECONDS: i64 = 3600;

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
        trust: Trust,
        permission_policy: String,
        session_seconds: Option<u32>,
    ) -> Result<Self, YorishiroError> {
        if session_seconds.is_some_and(|seconds| !MAX_SESSION_SECONDS_RANGE.contains(&seconds)) {
            return Err(invalid("session_seconds must be between 3600 and 43200"));
        }
        let txn = access::begin_tenant(db, actor, Action::CreateRole).await?;
        let issuer = reqwest::Url::parse(&trust.issuer)
            .map_err(|_| invalid("issuer must be an HTTPS URL"))?;
        if issuer.scheme() != "https"
            || issuer.query().is_some()
            || issuer.fragment().is_some()
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || [&trust.audience, &trust.subject]
                .iter()
                .any(|value| value.is_empty() || value.len() > 1024)
            || trust.issuer.len() > 1024
        {
            return Err(invalid("invalid OIDC issuer, audience or subject"));
        }
        if trust.public_key_pem.len() > 8192
            || !trust
                .public_key_pem
                .trim()
                .starts_with("-----BEGIN PUBLIC KEY-----")
            || !trust
                .public_key_pem
                .trim()
                .ends_with("-----END PUBLIC KEY-----")
            || trust.public_key_pem.matches("-----BEGIN ").count() != 1
            || DecodingKey::from_rsa_pem(trust.public_key_pem.as_bytes()).is_err()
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
            issuer: Set(trust.issuer),
            audience: Set(trust.audience),
            subject: Set(trust.subject),
            public_key_pem: Set(trust.public_key_pem),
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

    pub(crate) async fn exchange(
        db: &DatabaseConnection,
        role_id: Uuid,
        assertion: &str,
    ) -> Result<(access_keys::CreatedTenantAccessKey, u32), YorishiroError> {
        if assertion.len() > 16_384 {
            return Err(YorishiroError::Unauthenticated);
        }
        let role = Entity::find_by_id(role_id)
            .one(db)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let assertion_expiry = role.verify(assertion)?;
        crate::controllers::middleware::access_log::attributed(role.tenant_id);
        let txn = lock_tenant(db, role.tenant_id).await?;
        crate::models::tenant_tenants::Model::require_active(&txn, role.tenant_id).await?;
        // The role is immutable. Rechecking its ID after locking rules out a concurrent removal.
        if Entity::find_by_id(role.id)
            .one(&txn)
            .await
            .internal()?
            .is_none()
        {
            return Err(YorishiroError::Unauthenticated);
        }
        let now = crate::data::time::now();
        let remaining = assertion_expiry - now.timestamp();
        // A captured assertion can be replayed until it expires, so an issuer cannot hand out a long-lived one.
        if !(1..=MAX_ASSERTION_SECONDS).contains(&remaining) {
            return Err(YorishiroError::Unauthenticated);
        }
        let seconds = role
            .session_seconds
            .map(u32::try_from)
            .transpose()
            .internal()?
            .unwrap_or(DEFAULT_SESSION_SECONDS);
        let (expires_at, seconds) = access_keys::session_expiry(now.fixed_offset(), seconds, None);
        let key =
            access_keys::Entity::create_role_key(&txn, role.tenant_id, role.id, expires_at).await?;
        txn.commit().await.internal()?;
        tracing::info!(tenant_id = %role.tenant_id, role_id = %role.id, session_id = %key.id, "issued role session");
        Ok((key, seconds))
    }

    fn verify(&self, assertion: &str) -> Result<i64, YorishiroError> {
        #[derive(serde::Deserialize)]
        // `aud` is validated by `Validation::set_audience`, which accepts the string and array forms.
        struct Claims {
            exp: i64,
            nbf: Option<i64>,
        }
        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = 0;
        validation.validate_nbf = true;
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.set_issuer(&[&self.issuer]);
        validation.set_audience(&[&self.audience]);
        validation.sub = Some(self.subject.clone());
        let key = DecodingKey::from_rsa_pem(self.public_key_pem.as_bytes()).internal()?;
        let claims = decode::<Claims>(assertion, &key, &validation)
            .map_err(|_| YorishiroError::Unauthenticated)?
            .claims;
        if claims
            .nbf
            .is_some_and(|nbf| nbf > crate::data::time::now().timestamp())
        {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(claims.exp)
    }
}

async fn lock_tenant(
    db: &DatabaseConnection,
    tenant_id: Uuid,
) -> Result<DatabaseTransaction, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    Ok(txn)
}

fn invalid(message: &str) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message: message.into(),
        details: Vec::new(),
        hint: "provide an exact OIDC trust and a tenant-local IAM policy".into(),
    }
}
