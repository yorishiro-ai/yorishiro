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
        (expires_at, key_id): (Option<chrono::DateTime<chrono::FixedOffset>>, Option<Uuid>),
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
            oauth_key_id: Set(key_id),
            session_issuer_key_id: Set(Some(parent_id)),
            ..Default::default()
        }
        .insert(txn)
        .await
        .internal()?;
        Ok(token)
    }

    /// The key a successor stays tied to and the deadline it gets.
    /// A connection tied to a long-term key ends with the key, so the key's expiry replaces the refresh token's own.
    /// A token from before that keeps its own deadline, bounded by the key's.
    fn successor_expiry(
        row: &Model,
        client_id: &str,
        limit: Option<chrono::DateTime<chrono::FixedOffset>>,
    ) -> (Option<Uuid>, Option<chrono::DateTime<chrono::FixedOffset>>) {
        let key_id = row
            .oauth_key_id
            .filter(|_| Self::iam_client_key(client_id).is_some());
        if key_id.is_some() {
            (key_id, limit)
        } else {
            (
                None,
                row.expires_at
                    .map(|own| limit.map_or(own, |key| own.min(key))),
            )
        }
    }

    /// Records the long-term key a connection was made as, whose expiry bounds the connection and whose deletion removes its refresh tokens.
    pub(super) async fn tie_to_key(
        txn: &sea_orm::DatabaseTransaction,
        id: Uuid,
        key_id: Uuid,
    ) -> Result<(), YorishiroError> {
        Self::update_many()
            .col_expr(Column::OauthKeyId, sea_orm::sea_query::Expr::value(key_id))
            .filter(Column::Id.eq(id))
            .exec(txn)
            .await
            .internal()?;
        Ok(())
    }

    /// Deletes the refresh tokens of the OAuth connections made as a long-term key; the sessions already issued run to their expiry.
    pub(crate) async fn delete_refresh_tokens(
        txn: &impl sea_orm::ConnectionTrait,
        key_id: Uuid,
    ) -> Result<(), YorishiroError> {
        Self::delete_many()
            .filter(Column::OauthKeyId.eq(key_id))
            .filter(Column::Kind.eq(CredentialKind::McpRefresh.as_db_str()))
            .exec(txn)
            .await
            .internal()?;
        Ok(())
    }

    /// Caps the initial refresh window before the browser session's expiry is applied.
    pub(super) fn new_refresh_expiry(
        now: chrono::DateTime<chrono::FixedOffset>,
    ) -> chrono::DateTime<chrono::FixedOffset> {
        now + chrono::Duration::seconds(REFRESH_SECONDS)
    }

    /// Deletes every credential issued, directly or not, from `id`.
    ///
    /// One recursive statement collects the whole chain and deletes it, so the cost does not grow with the number of refresh rotations.
    pub(crate) async fn delete_descendants(
        txn: &impl sea_orm::ConnectionTrait,
        id: Uuid,
    ) -> Result<(), YorishiroError> {
        use sea_orm::sea_query::{
            Alias, CommonTableExpression, Expr, ExprTrait, Query, UnionType, WithClause,
        };

        let chain = Alias::new("chain");
        let keys = Alias::new("access_keys");
        let issuer = Alias::new("session_issuer_key_id");
        let mut children = Query::select();
        children
            .column(Column::Id)
            .from(keys.clone())
            .and_where(Expr::col(issuer.clone()).eq(id));
        let mut grandchildren = Query::select();
        grandchildren
            .expr(Expr::col((keys.clone(), Column::Id)))
            .from(keys.clone())
            .inner_join(
                chain.clone(),
                Expr::col((keys.clone(), issuer)).equals((chain.clone(), Column::Id)),
            );
        children.union(UnionType::Distinct, grandchildren);
        let cte = CommonTableExpression::new()
            .query(children)
            .table_name(chain.clone())
            .column(Column::Id)
            .to_owned();
        let mut members = Query::select();
        members.column(Column::Id).from(chain);
        let delete = Query::delete()
            .from_table(keys)
            .and_where(Expr::col(Column::Id).in_subquery(members))
            .to_owned()
            .with(WithClause::new().recursive(true).cte(cte).to_owned());
        txn.execute(&delete).await.internal()?;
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
        let (key_id, expires_at) = Self::successor_expiry(&row, client_id, limit);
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
        if let Some(key_id) = key_id {
            Self::tie_to_key(&txn, session.id, key_id).await?;
        }
        let next = Self::issue_refresh(
            &txn,
            row.tenant_id,
            user_id,
            row.id,
            (client_id, row.resource_tags),
            audience,
            (expires_at, key_id),
        )
        .await?;
        txn.commit().await.internal()?;
        Ok((session, next, seconds))
    }
}
