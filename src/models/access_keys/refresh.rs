//! Rotating refresh tokens for OAuth clients.
//!
//! A refresh token is a row of its own kind, found by a hash that also covers the client, so it cannot be presented as a key or by another client.
//! Each use marks it revoked and issues the next token with the same absolute expiry.
//! Presenting a used token again deletes everything issued from it.

use sea_orm::ActiveValue::Set;

use crate::models::_entities::access_keys::Column;

use super::{
    ActiveModel, ActiveModelTrait, AuthContext, ColumnTrait, CreatedTenantAccessKey,
    CredentialKind, DatabaseConnection, Entity, EntityTrait, Model, OAuthAudience, QueryFilter,
    ResultExt, Uuid, YorishiroError, browser, hash_key,
};

const REFRESH_SECONDS: i64 = 30 * 24 * 3600;

fn refresh_hash(token: &str, client_id: &str, audience: OAuthAudience) -> Vec<u8> {
    match audience {
        OAuthAudience::Mcp => hash_key(&format!("{token}:{client_id}")),
        OAuthAudience::Rest => hash_key(&format!("rest:{token}:{client_id}")),
    }
}

/// The client a code binding was made for.
pub(super) fn client_of(binding: &str) -> &str {
    binding.split('\n').next().unwrap_or(binding)
}

impl Entity {
    pub(super) async fn issue_refresh(
        txn: &sea_orm::DatabaseTransaction,
        tenant_id: Uuid,
        user_id: Uuid,
        parent_id: Uuid,
        (client_id, tags): (&str, serde_json::Value),
        audience: OAuthAudience,
        expires_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    ) -> Result<String, YorishiroError> {
        let token = loco_rs::hash::random_string(48);
        ActiveModel {
            tenant_id: Set(tenant_id),
            user_id: Set(Some(user_id)),
            key_hash: Set(refresh_hash(&token, client_id, audience)),
            resource_tags: Set(tags),
            key_prefix: Set("mcp-refresh".into()),
            kind: Set(CredentialKind::McpRefresh.as_db_str().into()),
            expires_at: Set(expires_at),
            session_issuer_key_id: Set(Some(parent_id)),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()?;
        Ok(token)
    }

    /// Caps the initial refresh window before the browser session's expiry is applied.
    pub(super) fn new_refresh_expiry(
        now: chrono::DateTime<chrono::FixedOffset>,
    ) -> chrono::DateTime<chrono::FixedOffset> {
        now + chrono::Duration::seconds(REFRESH_SECONDS)
    }

    /// Deletes every credential issued, directly or not, from `id`.
    pub(crate) async fn delete_descendants(
        txn: &impl sea_orm::ConnectionTrait,
        id: Uuid,
    ) -> Result<(), YorishiroError> {
        let mut frontier = vec![id];
        while let Some(parent) = frontier.pop() {
            let children = Self::find()
                .filter(Column::SessionIssuerKeyId.eq(parent))
                .all(txn)
                .await
                .internal()?;
            frontier.extend(children.iter().map(|child| child.id));
            Self::delete_many()
                .filter(Column::SessionIssuerKeyId.eq(parent))
                .exec(txn)
                .await
                .internal()?;
        }
        Ok(())
    }

    /// Exchanges a refresh token for a new session, the next refresh token and the session's remaining seconds.
    pub(crate) async fn refresh_oauth_session(
        db: &DatabaseConnection,
        token: &str,
        client_id: &str,
        audience: OAuthAudience,
        redirect: Option<&str>,
        resource: Option<&str>,
        allowed: &[String],
    ) -> Result<(CreatedTenantAccessKey, String, u32), YorishiroError> {
        if token.len() != 48 || !token.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            return Err(YorishiroError::Unauthenticated);
        }
        let hash = refresh_hash(token, client_id, audience);
        let found = Self::find()
            .filter(Column::Kind.eq(CredentialKind::McpRefresh.as_db_str()))
            .filter(Column::KeyHash.eq(hash))
            .one(db)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let txn = browser::lock(db, found.tenant_id).await?;
        let row = Self::find_by_id(found.id)
            .one(&txn)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let target = row.resource_tags["oauth_resource"].as_str();
        if (client_id.starts_with("iam:")
            && redirect.is_some_and(|uri| {
                row.resource_tags["oauth_redirect"] != serde_json::json!(hash_key(uri))
            }))
            || target.is_some_and(|url| !allowed.iter().any(|item| item == url))
            || (resource.is_some() && resource != target)
        {
            return Err(YorishiroError::Unauthenticated);
        }
        if row.revoked_at.is_some() {
            Self::delete_descendants(&txn, row.id).await?;
            txn.commit().await.internal()?;
            return Err(YorishiroError::Unauthenticated);
        }
        let now = crate::data::time::now().fixed_offset();
        if row.expires_at.is_some_and(|expiry| expiry <= now) {
            return Err(YorishiroError::Unauthenticated);
        }
        let user_id = row.user_id.ok_or(YorishiroError::Unauthenticated)?;
        let limit = Self::client_expiry(&txn, client_id, &row).await?;
        // A long-term key's connection ends with the key, so its expiry replaces the refresh token's own.
        let expires_at = if Self::iam_client_key(client_id).is_some() {
            limit
        } else {
            row.expires_at
        };
        if row.has_root_principal(&txn).await? {
            return Err(YorishiroError::Unauthenticated);
        }
        Model::current_context(
            &txn,
            &AuthContext {
                access_key_id: row.id,
                tenant_id: row.tenant_id,
                user_id: Some(user_id),
                workspace_id: None,
            },
        )
        .await?;
        if Self::update_many()
            .col_expr(Column::RevokedAt, sea_orm::sea_query::Expr::value(now))
            .filter(Column::Id.eq(row.id))
            .filter(Column::RevokedAt.is_null())
            .exec(&txn)
            .await
            .internal()?
            .rows_affected
            == 0
        {
            return Err(YorishiroError::Unauthenticated);
        }
        let (session_expiry, seconds) =
            super::session_expiry(now, super::CLIENT_SESSION_SECONDS, expires_at);
        if seconds == 0 {
            return Err(YorishiroError::Unauthenticated);
        }
        let session = Self::create_login_key(
            &txn,
            row.tenant_id,
            user_id,
            session_expiry,
            Some(audience.source(row.id)),
            target,
        )
        .await?;
        let next = Self::issue_refresh(
            &txn,
            row.tenant_id,
            user_id,
            row.id,
            (client_id, row.resource_tags),
            audience,
            expires_at,
        )
        .await?;
        txn.commit().await.internal()?;
        Ok((session, next, seconds))
    }
}
