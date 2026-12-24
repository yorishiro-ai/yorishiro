//! Issuing tenant keys, login keys and delegated keys.

use crate::models::_entities::access_keys::Column;

use super::{
    ActiveModel, ActiveModelTrait, ActiveValue, AuthContext, ColumnTrait, CreatedAccessKey,
    CreatedTenantAccessKey, CredentialKind, DatabaseConnection, Entity, EntityTrait, Model,
    PaginatorTrait, QueryFilter, ResultExt, SessionSource, Uuid, YorishiroError, hash_key,
};

impl Entity {
    pub(crate) async fn check_resource(
        db: &DatabaseConnection,
        id: Uuid,
        target: Option<&str>,
    ) -> Result<(), YorishiroError> {
        let key = Self::find_by_id(id)
            .one(db)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        if key.kind == CredentialKind::Temporary.as_db_str()
            && let Some(resource) = key.resource_tags["oauth_resource"].as_str()
            && Some(resource) != target
        {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(())
    }

    pub(crate) async fn create_login_key(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        user_id: Uuid,
        expires_at: chrono::DateTime<chrono::FixedOffset>,
        source: Option<SessionSource>,
        resource: Option<&str>,
    ) -> Result<CreatedTenantAccessKey, YorishiroError> {
        crate::models::iam::access::require_key_attribution(txn, tenant_id, Some(user_id)).await?;
        // Every session presents the same STS-shaped credential; its source says which entry point issued it.
        let (kind, marker) = (CredentialKind::Temporary, "YSIA");
        let (source, issuer) = source.map(SessionSource::into_columns).unzip();
        let mut tags = serde_json::json!({crate::models::resource_tags::NAME: "login"});
        if let Some(resource) = resource {
            tags["oauth_resource"] = resource.into();
        }
        insert_session(
            txn,
            ActiveModel {
                tenant_id: ActiveValue::Set(tenant_id),
                user_id: ActiveValue::Set(Some(user_id)),
                resource_tags: ActiveValue::Set(tags),
                session_source: ActiveValue::Set(
                    source.map(|source| source.as_db_str().to_owned()),
                ),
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
        resource: Option<&str>,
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
        let configured = crate::models::user_users::Entity::find_by_id(user_id)
            .one(&txn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?
            .session_seconds;
        let seconds = super::user_session_seconds(
            requested_seconds,
            configured,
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
            resource,
        )
        .await?;
        txn.commit().await.internal()?;
        Ok((token, seconds))
    }

    /// Issues a long-term key for an IAM user.
    /// A delegated credential's expiry bounds the new key. A direct login session's does not.
    pub(crate) async fn create_delegated_access_key(
        db: &DatabaseConnection,
        issuer: &AuthContext,
        resource_tags: std::collections::BTreeMap<String, String>,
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
        let source = super::SessionSourceKind::of(issuer_key.session_source.as_deref());
        if source.is_some_and(super::SessionSourceKind::is_oauth) {
            return Err(oauth_cannot_mint());
        }
        // Source-less temporary credentials issued before session sources also represent direct sign-in.
        let direct_login = source == Some(super::SessionSourceKind::Password)
            || (source.is_none() && issuer_key.kind == CredentialKind::Temporary.as_db_str());
        // A delegated credential bounds the new key; a direct login session does not.
        let expires_at = if direct_login {
            None
        } else {
            issuer_key.expires_at
        };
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
            secret_ciphertext: ActiveValue::Set(super::secret::encrypt(&plaintext)?),
            kind: ActiveValue::Set(CredentialKind::LongTerm.as_db_str().into()),
            resource_tags: ActiveValue::Set(tags),
            expires_at: ActiveValue::Set(expires_at),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .internal()?;
        let grant = inserted.grant_metadata()?;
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
    // A session is `id_secret_token`; an exchange-only code stays two parts.
    let plaintext = if matches!(
        kind,
        CredentialKind::BrowserCode | CredentialKind::McpRefresh
    ) {
        format!("{prefix}_{}", loco_rs::hash::random_string(48))
    } else {
        let secret = loco_rs::hash::random_string(48);
        let token = loco_rs::hash::random_string(48);
        key.session_token_hash = ActiveValue::Set(Some(hash_key(&token)));
        // A resource-bound bearer must not double as a signing credential.
        if !matches!(&key.resource_tags, ActiveValue::Set(tags) if tags.get("oauth_resource").is_some())
        {
            key.secret_ciphertext = ActiveValue::Set(super::secret::encrypt(&secret)?);
        }
        format!("{prefix}_{secret}_{token}")
    };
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
