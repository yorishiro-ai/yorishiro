//! Single-use browser approvals bound to a secret held by the client.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sea_orm::{ActiveValue::Set, DatabaseTransaction};

use crate::models::_entities::access_keys::Column;

use super::{
    ActiveModel, ActiveModelTrait, AuthContext, ColumnTrait, CreatedTenantAccessKey,
    CredentialKind, DatabaseConnection, Entity, EntityTrait, Model, OAuthAudience, QueryFilter,
    ResultExt, SessionSource, Uuid, YorishiroError, hash_key,
};

const CODE_SECONDS: i64 = 120;
const APPROVAL_TICKET: &str = "mcp-approval-ticket";
const LINK_CODE: &str = "mcp-link-code";

impl Entity {
    pub(crate) async fn oauth_client(
        db: &DatabaseConnection,
        prefix: &str,
    ) -> Result<AuthContext, YorishiroError> {
        let key = Self::find()
            .filter(Column::KeyPrefix.eq(prefix))
            .filter(Column::Kind.eq(CredentialKind::LongTerm.as_db_str()))
            .one(db)
            .await
            .internal()?
            .filter(Model::is_active)
            .ok_or(YorishiroError::Unauthenticated)?;
        if key.user_id.is_none() || key.has_root_principal(db).await? {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(AuthContext {
            tenant_id: key.tenant_id,
            user_id: key.user_id,
            access_key_id: key.id,
            workspace_id: None,
        })
    }

    /// The long-term key an `iam:` client stands for, or `None` for any other client.
    pub(super) fn iam_client_key(client: &str) -> Option<Uuid> {
        client
            .strip_prefix("iam:")
            .and_then(|id| Uuid::parse_str(id).ok())
    }

    // Recheck the issuing key under the membership lock before consuming a code or refresh token.
    // The expiry is the key's own, and `None` for a key that has none or a client that has no key.
    pub(super) async fn client_expiry(
        txn: &DatabaseTransaction,
        client: &str,
        owner: &Model,
    ) -> Result<Option<chrono::DateTime<chrono::FixedOffset>>, YorishiroError> {
        let Some(id) = client.strip_prefix("iam:") else {
            return Ok(None);
        };
        let id = Uuid::parse_str(id).map_err(|_| YorishiroError::Unauthenticated)?;
        let key = Self::find_by_id(id)
            .one(txn)
            .await
            .internal()?
            .filter(|key| {
                key.is_active()
                    && key.kind == CredentialKind::LongTerm.as_db_str()
                    && key.tenant_id == owner.tenant_id
                    && key.user_id == owner.user_id
            })
            .ok_or(YorishiroError::Unauthenticated)?;
        Ok(key.expires_at)
    }

    /// A connection made as a long-term key lives as long as that key.
    /// The sign-in or approval link only consents, so neither its expiry nor the refresh cap applies.
    fn first_refresh_expiry(
        client: &str,
        key_limit: Option<chrono::DateTime<chrono::FixedOffset>>,
        now: chrono::DateTime<chrono::FixedOffset>,
        parent_expiry: chrono::DateTime<chrono::FixedOffset>,
    ) -> Option<chrono::DateTime<chrono::FixedOffset>> {
        if Self::iam_client_key(client).is_some() {
            key_limit
        } else {
            Some(Self::new_refresh_expiry(now).min(parent_expiry))
        }
    }

    pub(crate) async fn approve_browser_code(
        db: &DatabaseConnection,
        actor: &AuthContext,
        challenge: &str,
        oauth_binding: Option<(&str, OAuthAudience)>,
    ) -> Result<String, YorishiroError> {
        if !valid_secret(challenge) {
            return Err(YorishiroError::Unauthenticated);
        }
        let txn = lock(db, actor.tenant_id).await?;
        let browser = active_browser(&txn, actor.access_key_id).await?;
        if let Some((binding, _)) = oauth_binding {
            Self::client_expiry(&txn, super::refresh::client_of(binding), &browser).await?;
        }
        if actor.user_id.is_none() || browser.user_id != actor.user_id {
            return Err(YorishiroError::Unauthenticated);
        }
        Model::current_context(&txn, actor).await?;
        if browser.has_root_principal(&txn).await? {
            return Err(YorishiroError::Unauthenticated);
        }

        let code = store_code(&txn, &browser, "browser-code", |code| {
            code_hash(challenge, code, oauth_binding)
        })
        .await?;
        txn.commit().await.internal()?;
        Ok(code)
    }

    pub(crate) async fn issue_approval_ticket(
        db: &DatabaseConnection,
        actor: &AuthContext,
        request: &str,
    ) -> Result<String, YorishiroError> {
        let txn = lock(db, actor.tenant_id).await?;
        let key = active_iam_issuer(&txn, actor.access_key_id).await?;
        let ticket = store_code(&txn, &key, APPROVAL_TICKET, |ticket| {
            approval_hash(ticket, request)
        })
        .await?;
        txn.commit().await.internal()?;
        Ok(ticket)
    }

    pub(crate) async fn approve_with_ticket(
        db: &DatabaseConnection,
        actor: &AuthContext,
        request: &str,
        ticket: &str,
        challenge: &str,
        binding: &str,
    ) -> Result<String, YorishiroError> {
        if !valid_secret(challenge) || !valid_code(ticket) {
            return Err(YorishiroError::Unauthenticated);
        }
        let txn = lock(db, actor.tenant_id).await?;
        let key = active_iam_issuer(&txn, actor.access_key_id).await?;
        let pending = Self::find()
            .filter(Column::Kind.eq(CredentialKind::BrowserCode.as_db_str()))
            .filter(Column::KeyPrefix.eq(APPROVAL_TICKET))
            .filter(Column::KeyHash.eq(approval_hash(ticket, request)))
            .filter(Column::SessionIssuerKeyId.eq(key.id))
            .one(&txn)
            .await
            .internal()?
            .filter(Model::is_active)
            .ok_or(YorishiroError::Unauthenticated)?;
        consume_code(&txn, pending.id).await?;
        let code = store_code(&txn, &key, LINK_CODE, |code| {
            code_hash(challenge, code, Some((binding, OAuthAudience::Mcp)))
        })
        .await?;
        txn.commit().await.internal()?;
        Ok(code)
    }

    pub(crate) async fn redeem_browser_code(
        db: &DatabaseConnection,
        code: &str,
        verifier: &str,
        oauth_binding: Option<(&str, OAuthAudience)>,
    ) -> Result<(CreatedTenantAccessKey, Option<String>, u32), YorishiroError> {
        let hash = redemption_hash(code, verifier, oauth_binding)?;
        let pending = Self::find()
            .filter(Column::Kind.eq(CredentialKind::BrowserCode.as_db_str()))
            .filter(Column::KeyPrefix.ne(APPROVAL_TICKET))
            .filter(Column::KeyHash.eq(hash))
            .one(db)
            .await
            .internal()?
            .ok_or(YorishiroError::Unauthenticated)?;
        let txn = lock(db, pending.tenant_id).await?;
        let pending = Self::find_by_id(pending.id)
            .one(&txn)
            .await
            .internal()?
            .filter(Model::is_active)
            .ok_or(YorishiroError::Unauthenticated)?;
        let issuer = code_issuer(&txn, &pending, oauth_binding).await?;
        let user_id = pending.user_id.ok_or(YorishiroError::Unauthenticated)?;
        if issuer.tenant_id != pending.tenant_id
            || issuer.user_id != Some(user_id)
            || issuer.has_root_principal(&txn).await?
        {
            return Err(YorishiroError::Unauthenticated);
        }
        Model::current_context(
            &txn,
            &AuthContext {
                access_key_id: issuer.id,
                tenant_id: issuer.tenant_id,
                user_id: Some(user_id),
                workspace_id: None,
            },
        )
        .await?;
        let now = crate::data::time::now().fixed_offset();
        let parent_expiry = if pending.key_prefix == LINK_CODE {
            issuer
                .expires_at
                .unwrap_or_else(|| Self::new_refresh_expiry(now))
        } else {
            issuer.expires_at.ok_or(YorishiroError::Unauthenticated)?
        };
        let oauth = if let Some((binding, audience)) = oauth_binding {
            let client = super::refresh::client_of(binding);
            let limit = Self::client_expiry(&txn, client, &pending).await?;
            Some((
                binding,
                audience,
                Self::first_refresh_expiry(client, limit, now, parent_expiry),
            ))
        } else {
            None
        };
        let (expiry, seconds) = super::session_expiry(
            now,
            super::CLIENT_SESSION_SECONDS,
            oauth.map_or(Some(parent_expiry), |(_, _, expires_at)| expires_at),
        );
        if seconds == 0 {
            return Err(YorishiroError::Unauthenticated);
        }
        consume_code(&txn, pending.id).await?;
        let tags = refresh_tags(oauth_binding);
        let session = Self::create_login_key(
            &txn,
            pending.tenant_id,
            user_id,
            expiry,
            Some(session_source(issuer.id, oauth_binding)),
            tags["oauth_resource"].as_str(),
        )
        .await?;
        let key_id = oauth_binding
            .and_then(|(binding, _)| Self::iam_client_key(super::refresh::client_of(binding)));
        if let Some(key_id) = key_id {
            Self::tie_to_key(&txn, session.id, key_id).await?;
        }
        let refresh = match oauth {
            Some((binding, audience, expires_at)) => Some(
                Self::issue_refresh(
                    &txn,
                    pending.tenant_id,
                    user_id,
                    session.id,
                    (super::refresh::client_of(binding), tags),
                    audience,
                    (expires_at, key_id),
                )
                .await?,
            ),
            None => None,
        };
        txn.commit().await.internal()?;
        Ok((session, refresh, seconds))
    }
}

/// Hanging a connection off its long-term key, not the sign-in, lets the key end it and a sign-out leave it.
fn session_source(issuer: Uuid, oauth_binding: Option<(&str, OAuthAudience)>) -> SessionSource {
    oauth_binding.map_or(SessionSource::Browser(issuer), |(binding, audience)| {
        audience
            .source(Entity::iam_client_key(super::refresh::client_of(binding)).unwrap_or(issuer))
    })
}

async fn code_issuer(
    txn: &DatabaseTransaction,
    pending: &Model,
    oauth_binding: Option<(&str, OAuthAudience)>,
) -> Result<Model, YorishiroError> {
    let issuer_id = pending
        .session_issuer_key_id
        .ok_or(YorishiroError::Unauthenticated)?;
    if pending.key_prefix != LINK_CODE {
        return active_browser(txn, issuer_id).await;
    }
    let client = format!("iam:{issuer_id}");
    if !matches!(oauth_binding, Some((binding, OAuthAudience::Mcp)) if super::refresh::client_of(binding) == client)
    {
        return Err(YorishiroError::Unauthenticated);
    }
    active_iam_issuer(txn, issuer_id).await
}

async fn store_code(
    txn: &DatabaseTransaction,
    issuer: &Model,
    prefix: &str,
    hash: impl FnOnce(&str) -> Vec<u8>,
) -> Result<String, YorishiroError> {
    let code = loco_rs::hash::random_string(48);
    ActiveModel {
        tenant_id: Set(issuer.tenant_id),
        user_id: Set(issuer.user_id),
        key_hash: Set(hash(&code)),
        key_prefix: Set(prefix.into()),
        kind: Set(CredentialKind::BrowserCode.as_db_str().into()),
        expires_at: Set(Some(
            (crate::data::time::now() + chrono::Duration::seconds(CODE_SECONDS)).fixed_offset(),
        )),
        session_issuer_key_id: Set(Some(issuer.id)),
        ..Default::default()
    }
    .insert(txn)
    .await
    .internal()?;
    Ok(code)
}

async fn active_iam_issuer(txn: &DatabaseTransaction, id: Uuid) -> Result<Model, YorishiroError> {
    let key = Entity::find_by_id(id)
        .one(txn)
        .await
        .internal()?
        .filter(|key| key.is_active() && key.kind == CredentialKind::LongTerm.as_db_str())
        .ok_or(YorishiroError::Unauthenticated)?;
    if key.user_id.is_none() || key.has_root_principal(txn).await? {
        return Err(YorishiroError::Unauthenticated);
    }
    Model::current_context(
        txn,
        &AuthContext {
            access_key_id: key.id,
            tenant_id: key.tenant_id,
            user_id: key.user_id,
            workspace_id: None,
        },
    )
    .await?;
    Ok(key)
}

fn approval_hash(ticket: &str, request: &str) -> Vec<u8> {
    hash_key(&format!("mcp-approval:{ticket}:{request}"))
}

async fn consume_code(txn: &DatabaseTransaction, id: Uuid) -> Result<(), YorishiroError> {
    if Entity::delete_by_id(id)
            // The code may expire between the active check and this delete.
            .filter(Column::ExpiresAt.gt(crate::data::time::now().fixed_offset()))
            .exec(txn)
            .await
            .internal()?
            .rows_affected
        == 0
    {
        return Err(YorishiroError::Unauthenticated);
    }
    Ok(())
}

fn refresh_tags(oauth: Option<(&str, OAuthAudience)>) -> serde_json::Value {
    let mut tags = serde_json::json!({});
    if let Some((binding, _)) = oauth {
        let mut parts = binding.split('\n');
        let client = parts.next().unwrap_or_default();
        let redirect = parts.next();
        if client.starts_with("iam:") {
            tags["oauth_redirect"] = serde_json::json!(redirect.map(hash_key));
        }
        if let Some(resource) = parts.next() {
            tags["oauth_resource"] = resource.into();
        }
    }
    tags
}

fn redemption_hash(
    code: &str,
    verifier: &str,
    oauth_binding: Option<(&str, OAuthAudience)>,
) -> Result<Vec<u8>, YorishiroError> {
    let valid_verifier = if oauth_binding.is_some() {
        (43..=128).contains(&verifier.len())
            && verifier
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
    } else {
        valid_secret(verifier)
    };
    if !valid_verifier || !valid_code(code) {
        return Err(YorishiroError::Unauthenticated);
    }
    let challenge = URL_SAFE_NO_PAD.encode(hash_key(verifier));
    Ok(code_hash(&challenge, code, oauth_binding))
}

fn valid_code(code: &str) -> bool {
    code.len() == 48 && code.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn code_hash(challenge: &str, code: &str, oauth_binding: Option<(&str, OAuthAudience)>) -> Vec<u8> {
    match oauth_binding {
        None => hash_key(&format!("{challenge}:{code}")),
        Some((binding, OAuthAudience::Mcp)) => hash_key(&format!("{challenge}:{code}:{binding}")),
        Some((binding, OAuthAudience::Rest)) => {
            hash_key(&format!("rest:{challenge}:{code}:{binding}"))
        }
    }
}

async fn active_browser(txn: &DatabaseTransaction, id: Uuid) -> Result<Model, YorishiroError> {
    Entity::find_by_id(id)
        .one(txn)
        .await
        .internal()?
        .filter(|key| {
            key.is_active()
                && (key.kind == CredentialKind::WebSession.as_db_str()
                    || super::SessionSourceKind::of(key.session_source.as_deref())
                        == Some(super::SessionSourceKind::Password))
        })
        .ok_or(YorishiroError::Unauthenticated)
}

pub(super) async fn lock(
    db: &DatabaseConnection,
    tenant_id: Uuid,
) -> Result<DatabaseTransaction, YorishiroError> {
    let txn = crate::db::begin_write(db).await.internal()?;
    crate::db::lock_tenant_membership(&txn, tenant_id)
        .await
        .internal()?;
    Ok(txn)
}

fn valid_secret(value: &str) -> bool {
    value.len() == 43
        && URL_SAFE_NO_PAD
            .decode(value)
            .is_ok_and(|bytes| bytes.len() == 32)
}
