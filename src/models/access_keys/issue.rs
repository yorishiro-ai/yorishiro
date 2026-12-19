//! Issuing tenant keys, login keys and delegated keys.

use crate::models::_entities::access_keys::Column;

use super::{
    AccessKeyLifetime, ActiveModel, ActiveModelTrait, ActiveValue, AuthContext, ColumnTrait,
    CreatedAccessKey, CreatedTenantAccessKey, CredentialKind, DatabaseConnection, Entity,
    EntityTrait, Model, PaginatorTrait, QueryFilter, ResultExt, SessionSource, Uuid,
    YorishiroError, hash_key,
};

impl Entity {
    pub(crate) async fn create_workload_key(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        role_id: Uuid,
        expires_at: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<CreatedTenantAccessKey, YorishiroError> {
        insert_session(
            txn,
            ActiveModel {
                tenant_id: ActiveValue::Set(tenant_id),
                session_source: ActiveValue::Set(Some("workload_oidc".into())),
                workload_role_id: ActiveValue::Set(Some(role_id)),
                ..Default::default()
            },
            // A workload session is an ordinary temporary session; `workload_role_id` is its principal.
            CredentialKind::Temporary,
            "YSIA",
            expires_at,
        )
        .await
    }

    pub(crate) async fn create_login_key(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        user_id: Uuid,
        expires_at: chrono::DateTime<chrono::FixedOffset>,
        source: Option<SessionSource>,
    ) -> Result<CreatedTenantAccessKey, YorishiroError> {
        crate::models::iam::access::require_key_attribution(txn, tenant_id, Some(user_id)).await?;
        let (kind, marker) = match source {
            Some(SessionSource::WebPassword) => (CredentialKind::WebSession, "YSWS"),
            Some(SessionSource::McpOAuth(_)) => (CredentialKind::McpOAuth, "YSMC"),
            Some(SessionSource::RestOAuth(_)) => (CredentialKind::RestOAuth, "YSRA"),
            _ => (CredentialKind::Temporary, "YSIA"),
        };
        let (source, issuer) = source.map(SessionSource::into_columns).unzip();
        insert_session(
            txn,
            ActiveModel {
                tenant_id: ActiveValue::Set(tenant_id),
                user_id: ActiveValue::Set(Some(user_id)),
                resource_tags: ActiveValue::Set(
                    serde_json::json!({ crate::models::resource_tags::NAME: "login" }),
                ),
                session_source: ActiveValue::Set(source.map(str::to_owned)),
                session_issuer_key_id: ActiveValue::Set(issuer.flatten()),
                ..Default::default()
            },
            kind,
            marker,
            expires_at,
        )
        .await
    }

    pub(crate) async fn exchange_long_term_key(
        db: &DatabaseConnection,
        caller: &AuthContext,
        requested_seconds: Option<u32>,
    ) -> Result<(CreatedTenantAccessKey, u32), YorishiroError> {
        let txn = crate::db::begin_write(db).await.internal()?;
        // Revoking or disabling a key takes this lock first, so reading the key after it sees that outcome rather than a state about to be replaced.
        crate::db::lock_tenant_membership(&txn, caller.tenant_id)
            .await
            .internal()?;
        let key = Self::find_by_id(caller.access_key_id)
            .one(&txn)
            .await
            .internal()?
            .filter(|key| {
                key.tenant_id == caller.tenant_id
                    && key.user_id == caller.user_id
                    && key.kind == CredentialKind::LongTerm.as_db_str()
                    && key.is_active()
            })
            .ok_or(YorishiroError::Unauthenticated)?;
        let user_id = key.user_id.ok_or(YorishiroError::Unauthenticated)?;
        let user = crate::models::user_users::Entity::find_by_id(user_id)
            .one(&txn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let seconds = super::user_session_seconds(
            requested_seconds,
            user.session_seconds,
            key.has_root_principal(&txn).await?,
        )?;
        let (expires_at, seconds) = super::session_expiry(
            crate::data::time::now().fixed_offset(),
            seconds,
            key.expires_at,
        );
        if seconds < *super::SESSION_SECONDS_RANGE.start() {
            return Err(YorishiroError::Unauthenticated);
        }
        let token = Self::create_login_key(
            &txn,
            key.tenant_id,
            user_id,
            expires_at,
            Some(SessionSource::AccessKey(key.id)),
        )
        .await?;
        txn.commit().await.internal()?;
        Ok((token, seconds))
    }

    /// Issues a long-term key for an IAM user.
    /// A delegated credential's lifetime bounds the new key. A direct login session's does not.
    pub(crate) async fn create_delegated_access_key(
        db: &DatabaseConnection,
        issuer: &AuthContext,
        resource_tags: std::collections::BTreeMap<String, String>,
        lifetime: AccessKeyLifetime,
    ) -> Result<CreatedAccessKey, YorishiroError> {
        let txn = crate::db::begin_write(db).await.internal()?;
        let tags = crate::models::resource_tags::from_map(
            resource_tags,
            crate::models::resource_tags::Keys::Exact,
        )?;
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
        let source = issuer_key.session_source.as_deref();
        if SessionSource::is_oauth(source) {
            return Err(oauth_cannot_mint());
        }
        let now = crate::data::time::now();
        let mut expires_at = lifetime
            .duration()
            .map(|duration| (now + duration).fixed_offset());
        // Source-less temporary credentials issued before session sources also represent direct sign-in.
        let direct_login = source == Some(SessionSource::PASSWORD)
            || (source.is_none() && issuer_key.kind == CredentialKind::Temporary.as_db_str());
        if let Some(limit) = issuer_key.expires_at.filter(|_| !direct_login) {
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
            resource_tags: ActiveValue::Set(tags),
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
            resource_tags: inserted.resource_tags,
            created_at: inserted.created_at,
            plaintext,
        })
    }
}

async fn insert_session(
    txn: &sea_orm::DatabaseTransaction,
    mut key: ActiveModel,
    kind: CredentialKind,
    marker: &str,
    expires_at: chrono::DateTime<chrono::FixedOffset>,
) -> Result<CreatedTenantAccessKey, YorishiroError> {
    let prefix = format!("{marker}{}", loco_rs::hash::random_string(16));
    let plaintext = format!("{prefix}_{}", loco_rs::hash::random_string(48));
    key.key_hash = ActiveValue::Set(hash_key(&plaintext));
    key.key_prefix = ActiveValue::Set(prefix);
    key.kind = ActiveValue::Set(kind.as_db_str().into());
    key.expires_at = ActiveValue::Set(Some(expires_at));
    let key = key.insert(txn).await.internal()?;
    crate::controllers::middleware::access_log::noted_session(&key);
    Ok(CreatedTenantAccessKey {
        id: key.id,
        plaintext,
    })
}

fn oauth_cannot_mint() -> YorishiroError {
    YorishiroError::AccessDenied {
        message: "an OAuth session cannot create a long-term access key".into(),
        hint: "sign in with a password or an existing access key to create one".into(),
    }
}

fn long_term_requires_iam_user() -> YorishiroError {
    YorishiroError::AccessDenied {
        message: "long-term access keys require an IAM user".into(),
        hint: "create an IAM user, grant iam:CreateAccessKey, and issue the key as that user"
            .into(),
    }
}
