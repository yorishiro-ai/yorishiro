//! Issuing tenant keys, login keys and delegated keys.

use crate::models::_entities::access_keys::Column;

use super::{
    AccessKeyLifetime, ActiveModel, ActiveModelTrait, ActiveValue, AuthContext, ColumnTrait,
    CreatedAccessKey, CreatedTenantAccessKey, CredentialKind, DatabaseConnection, Entity,
    EntityTrait, LOGIN_SESSION_HOURS, Model, PaginatorTrait, QueryFilter, ResultExt, Uuid,
    YorishiroError, generate_key, hash_key, validate_key_name,
};

impl Entity {
    /// Issues a key for a tenant, optionally attributed to one of its users.
    pub async fn create_tenant_access_key(
        db: &DatabaseConnection,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        name: &str,
    ) -> Result<CreatedTenantAccessKey, YorishiroError> {
        use crate::models::_entities::tenant_tenants;

        let txn = crate::db::begin_write(db).await.internal()?;
        let name = validate_key_name(name)?;
        let exists = tenant_tenants::Entity::find_by_id(tenant_id)
            .count(&txn)
            .await
            .internal()?
            > 0;
        if !exists {
            return Err(YorishiroError::not_found(format!(
                "tenant '{tenant_id}' does not exist"
            )));
        }
        crate::models::iam::access::require_key_attribution(&txn, tenant_id, user_id).await?;
        let (prefix, plaintext) = generate_key();
        let inserted = ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            user_id: ActiveValue::Set(user_id),
            key_hash: ActiveValue::Set(hash_key(&plaintext)),
            key_prefix: ActiveValue::Set(prefix),
            name: ActiveValue::Set(name),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .internal()?;
        txn.commit().await.internal()?;
        Ok(CreatedTenantAccessKey {
            id: inserted.id,
            plaintext,
        })
    }

    pub(crate) async fn create_login_key(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<CreatedTenantAccessKey, YorishiroError> {
        crate::models::iam::access::require_key_attribution(txn, tenant_id, Some(user_id)).await?;
        let (prefix, plaintext) = generate_key();
        let inserted = ActiveModel {
            tenant_id: ActiveValue::Set(tenant_id),
            user_id: ActiveValue::Set(Some(user_id)),
            key_hash: ActiveValue::Set(hash_key(&plaintext)),
            key_prefix: ActiveValue::Set(prefix),
            name: ActiveValue::Set("login".to_string()),
            expires_at: ActiveValue::Set(Some(
                (crate::data::time::now() + chrono::Duration::hours(LOGIN_SESSION_HOURS)).into(),
            )),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()?;
        Ok(CreatedTenantAccessKey {
            id: inserted.id,
            plaintext,
        })
    }

    /// Issues a long-term key for an IAM user without extending the issuer's lifetime.
    pub(crate) async fn create_delegated_access_key(
        db: &DatabaseConnection,
        issuer: &AuthContext,
        name: &str,
        lifetime: AccessKeyLifetime,
    ) -> Result<CreatedAccessKey, YorishiroError> {
        let txn = crate::db::begin_write(db).await.internal()?;
        let name = validate_key_name(name)?;
        crate::models::iam::access::require_key_attribution(&txn, issuer.tenant_id, issuer.user_id)
            .await?;
        crate::models::iam::access::require_iam_action(
            &txn,
            issuer,
            crate::models::iam::policy::Action::CreateAccessKey,
            crate::models::iam::policy::Resource::Tenant {
                tenant_id: issuer.tenant_id,
            },
        )
        .await?;
        let Some(user_id) = issuer.user_id else {
            return Err(long_term_requires_iam_user());
        };
        if Model::is_root_credential(&txn, issuer.access_key_id).await? {
            return Err(long_term_requires_iam_user());
        }
        let issuer_key = Self::find_by_id(issuer.access_key_id)
            .one(&txn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let now = crate::data::time::now();
        let mut expires_at = lifetime
            .duration()
            .map(|duration| (now + duration).fixed_offset());
        if let Some(limit) = issuer_key.expires_at {
            if expires_at.is_some_and(|expiry| expiry > limit) {
                return Err(YorishiroError::AccessDenied {
                    message: "requested expiry exceeds the issuing key's lifetime".into(),
                    hint: "omit lifetime to inherit the expiry, or choose a shorter lifetime"
                        .into(),
                });
            }
            expires_at = Some(expires_at.unwrap_or(limit));
        }
        let count = Self::find()
            .filter(Column::TenantId.eq(issuer.tenant_id))
            .filter(Column::UserId.eq(user_id))
            .filter(Column::Kind.eq(CredentialKind::LongTerm.as_db_str()))
            .filter(Column::RevokedAt.is_null())
            .count(&txn)
            .await
            .internal()?;
        if count >= 2 {
            return Err(YorishiroError::AccessDenied {
                message: "an IAM user can hold at most two long-term access keys".into(),
                hint: "revoke an existing key before issuing another".into(),
            });
        }
        let id: String = std::iter::repeat_with(|| loco_rs::hash::random_string(32))
            .flat_map(String::into_bytes)
            .filter(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
            .take(16)
            .map(char::from)
            .collect();
        let prefix = format!("YKIA{id}");
        let plaintext = loco_rs::hash::random_string(40);
        let inserted = ActiveModel {
            tenant_id: ActiveValue::Set(issuer.tenant_id),
            user_id: ActiveValue::Set(issuer.user_id),
            key_hash: ActiveValue::Set(hash_key(&format!("{prefix}:{plaintext}"))),
            key_prefix: ActiveValue::Set(prefix),
            kind: ActiveValue::Set(CredentialKind::LongTerm.as_db_str().into()),
            name: ActiveValue::Set(name),
            expires_at: ActiveValue::Set(expires_at),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .internal()?;
        let grant = inserted.grant_metadata();
        crate::models::api_events::record(
            issuer,
            crate::models::iam::policy::Action::CreateAccessKey,
            &serde_json::json!({"access_key_id": inserted.id}),
        )?;
        txn.commit().await.internal()?;

        Ok(CreatedAccessKey {
            id: inserted.id,
            grant,
            key_prefix: inserted.key_prefix,
            name: inserted.name,
            created_at: inserted.created_at,
            plaintext,
        })
    }
}

fn long_term_requires_iam_user() -> YorishiroError {
    YorishiroError::AccessDenied {
        message: "long-term access keys require an IAM user".into(),
        hint: "create an IAM user, grant iam:CreateAccessKey, and issue the key as that user"
            .into(),
    }
}
