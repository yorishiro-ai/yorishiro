//! Listing, updating and deleting access keys.

use crate::models::_entities::access_keys::Column;

use super::{
    AccessKeyChange, ActiveModel, ActiveModelTrait, ActiveValue, AuthContext, ColumnTrait,
    ConnectionTrait, DatabaseConnection, Entity, EntityTrait, Expr, KeyGrant, Model, QueryFilter,
    QueryOrder, ResultExt, Uuid, YorishiroError, generate_key, hash_key,
};

/// A `ysr_` key as an operator sees it: no secret, and when it was last used.
#[derive(serde::Serialize)]
pub struct LegacyKeyRecord {
    pub access_key_id: Uuid,
    pub tenant_id: Uuid,
    pub user_id: Option<Uuid>,
    pub key_prefix: String,
    pub enabled: bool,
    pub created_at: chrono::DateTime<chrono::FixedOffset>,
    pub last_used_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub expires_at: Option<chrono::DateTime<chrono::FixedOffset>>,
}

impl From<Model> for LegacyKeyRecord {
    fn from(key: Model) -> Self {
        Self {
            access_key_id: key.id,
            tenant_id: key.tenant_id,
            user_id: key.user_id,
            key_prefix: key.key_prefix,
            enabled: key.enabled,
            created_at: key.created_at,
            last_used_at: key.last_used_at,
            expires_at: key.expires_at,
        }
    }
}

impl Entity {
    pub(crate) async fn logout(
        db: &DatabaseConnection,
        actor: &AuthContext,
    ) -> Result<(), YorishiroError> {
        let txn = crate::db::begin_write(db).await.internal()?;
        crate::db::lock_tenant_membership(&txn, actor.tenant_id)
            .await
            .internal()?;
        let current = Model::current_context(&txn, actor).await?;
        let session = Self::find_by_id(current.access_key_id)
            .one(&txn)
            .await
            .internal()?
            .filter(|key| {
                let sign_in = [
                    super::CredentialKind::Temporary,
                    super::CredentialKind::WebSession,
                    super::CredentialKind::McpOAuth,
                    super::CredentialKind::RestOAuth,
                ]
                .iter()
                .any(|kind| key.kind == kind.as_db_str());
                // A temporary key without a source is a direct sign-in too: SSO and setup issue those.
                let source = (key.kind == super::CredentialKind::Temporary.as_db_str()
                    && key.session_source.is_none())
                    || super::SessionSourceKind::of(key.session_source.as_deref()).is_some_and(
                        |source| {
                            matches!(
                                source,
                                super::SessionSourceKind::Password
                                    | super::SessionSourceKind::Browser
                                    | super::SessionSourceKind::McpOAuth
                                    | super::SessionSourceKind::RestOAuth
                            )
                        },
                    );
                sign_in && source
            })
            .ok_or(YorishiroError::Unauthenticated)?;
        Self::delete_for_tenant(&txn, current.tenant_id, session.id).await?;
        // A signed-out OAuth session must not be renewed from its refresh token.
        // The session itself is already gone, so it may also be a descendant.
        if super::SessionSourceKind::of(session.session_source.as_deref())
            .is_some_and(super::SessionSourceKind::is_oauth)
        {
            Self::delete_descendants(&txn, session.id).await?;
            if let Some(issuer) = session.session_issuer_key_id {
                let refresh = Self::find_by_id(issuer)
                    .filter(Column::Kind.eq(super::CredentialKind::McpRefresh.as_db_str()))
                    .one(&txn)
                    .await
                    .internal()?;
                if let Some(refresh) = refresh {
                    Self::delete_descendants(&txn, refresh.id).await?;
                }
            }
        }
        txn.commit().await.internal()
    }

    pub(crate) async fn purge_expired_sessions(
        db: &DatabaseConnection,
    ) -> Result<(), YorishiroError> {
        Self::delete_many()
            .filter(Column::Kind.is_in([
                super::CredentialKind::Temporary.as_db_str(),
                super::CredentialKind::WebSession.as_db_str(),
                super::CredentialKind::BrowserCode.as_db_str(),
                super::CredentialKind::McpOAuth.as_db_str(),
                super::CredentialKind::RestOAuth.as_db_str(),
                super::CredentialKind::McpRefresh.as_db_str(),
            ]))
            .filter(Column::ExpiresAt.lte(crate::data::time::now().fixed_offset()))
            .exec(db)
            .await
            .internal()?;
        // Neither a revoked key nor an expired one signs again, and an expiry cannot be extended.
        Self::update_many()
            .col_expr(Column::SecretCiphertext, Expr::val(None::<Vec<u8>>))
            .filter(
                sea_orm::Condition::any()
                    .add(Column::RevokedAt.is_not_null())
                    .add(Column::ExpiresAt.lte(crate::data::time::now().fixed_offset())),
            )
            .filter(Column::SecretCiphertext.is_not_null())
            .exec(db)
            .await
            .internal()?;
        // A refresh token with no expiry is kept for the retention window after it is used, so a replay still ends its chain.
        Self::delete_many()
            .filter(Column::Kind.eq(super::CredentialKind::McpRefresh.as_db_str()))
            .filter(Column::ExpiresAt.is_null())
            .filter(
                Column::RevokedAt
                    .lte((crate::data::time::now() - chrono::Duration::days(30)).fixed_offset()),
            )
            .exec(db)
            .await
            .internal()?;
        Ok(())
    }

    /// The `ysr_` keys that can still authenticate, across tenants, for an operator deciding when to retire them.
    pub async fn legacy_inventory(
        db: &DatabaseConnection,
    ) -> Result<Vec<LegacyKeyRecord>, YorishiroError> {
        let keys = Self::find()
            .filter(Column::Kind.eq(super::CredentialKind::Legacy.as_db_str()))
            .filter(Column::RevokedAt.is_null())
            .filter(Column::Enabled.eq(true))
            .filter(
                sea_orm::Condition::any()
                    .add(Column::ExpiresAt.is_null())
                    .add(Column::ExpiresAt.gt(crate::data::time::now().fixed_offset())),
            )
            .order_by_asc(Column::CreatedAt)
            .order_by_asc(Column::Id)
            .all(db)
            .await
            .internal()?;
        Ok(keys.into_iter().map(LegacyKeyRecord::from).collect())
    }

    /// Every key in a tenant, oldest first.
    pub(crate) async fn list_with_grants_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
    ) -> Result<Vec<(Model, KeyGrant)>, YorishiroError> {
        let txn = crate::models::iam::access::begin_tenant(
            db,
            actor,
            crate::models::iam::policy::Action::ListAccessKeys,
        )
        .await?;
        let mut records = Vec::new();
        for key in Self::list_for_tenant(&txn, actor.tenant_id).await? {
            let grant = key.grant_metadata()?;
            records.push((key, grant));
        }
        Ok(records)
    }

    /// The tenant's long-term keys, oldest first. Sessions are not IAM access keys.
    pub(crate) async fn list_for_tenant(
        conn: &impl ConnectionTrait,
        tenant_id: Uuid,
    ) -> Result<Vec<Model>, YorishiroError> {
        Self::find()
            .filter(Column::TenantId.eq(tenant_id))
            .filter(Column::Kind.eq(super::CredentialKind::LongTerm.as_db_str()))
            .order_by_asc(Column::CreatedAt)
            .order_by_asc(Column::Id)
            .all(conn)
            .await
            .internal()
    }

    /// Deletes one of a tenant's keys without allowing an id from another tenant to match.
    pub async fn delete_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
        access_key_id: Uuid,
    ) -> Result<(), YorishiroError> {
        crate::models::iam::access::run_tenant(
            db,
            actor,
            crate::models::iam::policy::Action::DeleteAccessKey,
            async |txn| {
                Self::management_target(txn, actor, access_key_id).await?;
                Self::delete_for_tenant(txn, actor.tenant_id, access_key_id).await?;
                // Sessions already issued run to their expiry. Refresh tokens can never be used again, so they are not kept.
                Self::delete_refresh_tokens(txn, access_key_id).await?;
                crate::models::api_events::record(
                    actor,
                    crate::models::iam::policy::Action::DeleteAccessKey,
                    &serde_json::json!({"access_key_id": access_key_id}),
                )?;
                Ok(())
            },
        )
        .await
    }

    /// Changes an access key's tags or enabled flag within the actor's tenant.
    ///
    /// A caller that is not a tenant root key cannot extend a key beyond its own expiry.
    pub(crate) async fn update_as(
        db: &DatabaseConnection,
        actor: &AuthContext,
        access_key_id: Uuid,
        change: AccessKeyChange,
    ) -> Result<(Model, KeyGrant), YorishiroError> {
        crate::models::iam::access::run_tenant(
            db,
            actor,
            crate::models::iam::policy::Action::UpdateAccessKey,
            async |txn| {
                let mut key = Self::management_target(txn, actor, access_key_id).await?;
                let tags = if change.resource_tags.is_empty() {
                    None
                } else {
                    crate::models::resource_tags::apply_changes(
                        &mut key.resource_tags,
                        change.resource_tags,
                        crate::models::resource_tags::Keys::Exact,
                    )?;
                    Some(std::mem::take(&mut key.resource_tags))
                };
                let mut active: ActiveModel = key.into();
                if let Some(tags) = tags {
                    active.resource_tags = ActiveValue::Set(tags);
                }
                if let Some(enabled) = change.enabled {
                    active.enabled = ActiveValue::Set(enabled);
                }
                let updated = active.update(txn).await.map_err(|error| {
                    YorishiroError::not_found_on_missing(error, "access key was not found")
                })?;
                let grant = updated.grant_metadata()?;
                crate::models::api_events::record(
                    actor,
                    crate::models::iam::policy::Action::UpdateAccessKey,
                    &serde_json::json!({"access_key_id": access_key_id}),
                )?;
                Ok((updated, grant))
            },
        )
        .await
    }

    async fn management_target(
        txn: &sea_orm::DatabaseTransaction,
        actor: &AuthContext,
        access_key_id: Uuid,
    ) -> Result<Model, YorishiroError> {
        let key = Self::find_by_id(access_key_id)
            .filter(Column::TenantId.eq(actor.tenant_id))
            .filter(Column::RevokedAt.is_null())
            // Sessions end by expiry or sign-out, as in AWS.
            .filter(Column::Kind.eq(super::CredentialKind::LongTerm.as_db_str()))
            .one(txn)
            .await
            .internal()?
            .ok_or_else(|| {
                YorishiroError::not_found(format!("access key '{access_key_id}' was not found"))
            })?;
        if key.has_root_principal(txn).await?
            && !Model::is_root_credential(txn, actor.access_key_id).await?
        {
            return Err(YorishiroError::AccessDenied {
                message: "only a tenant root key can manage root credentials".into(),
                hint: "use a key of the tenant root user".into(),
            });
        }
        Ok(key)
    }

    pub(crate) async fn revoke_matching(
        conn: &impl ConnectionTrait,
        condition: sea_orm::Condition,
    ) -> Result<(), YorishiroError> {
        let keys = Self::find()
            .filter(condition)
            .filter(Column::RevokedAt.is_null())
            .all(conn)
            .await
            .internal()?;
        for key in keys {
            Self::delete_for_tenant(conn, key.tenant_id, key.id).await?;
        }
        Ok(())
    }

    async fn delete_for_tenant(
        conn: &impl ConnectionTrait,
        tenant_id: Uuid,
        access_key_id: Uuid,
    ) -> Result<(), YorishiroError> {
        let result = Self::update_many()
            .col_expr(Column::RevokedAt, Expr::val(crate::data::time::now()))
            .col_expr(Column::KeyHash, Expr::val(hash_key(&generate_key().1)))
            // A revoked key never signs again, so nothing may keep what would let it.
            .col_expr(Column::SecretCiphertext, Expr::val(None::<Vec<u8>>))
            .filter(Column::Id.eq(access_key_id))
            .filter(Column::TenantId.eq(tenant_id))
            .filter(Column::RevokedAt.is_null())
            .exec(conn)
            .await
            .internal()?;

        if result.rows_affected == 0 {
            Err(YorishiroError::not_found(format!(
                "access key '{access_key_id}' was not found"
            )))
        } else {
            Ok(())
        }
    }
}
