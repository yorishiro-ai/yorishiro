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

    // Recheck the issuing key under the membership lock before consuming a code or refresh token.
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
        let user_id = actor.user_id.ok_or(YorishiroError::Unauthenticated)?;
        Model::current_context(&txn, actor).await?;
        if browser.has_root_principal(&txn).await? {
            return Err(YorishiroError::Unauthenticated);
        }

        let code = loco_rs::hash::random_string(48);
        ActiveModel {
            tenant_id: Set(actor.tenant_id),
            user_id: Set(Some(user_id)),
            key_hash: Set(code_hash(challenge, &code, oauth_binding)),
            key_prefix: Set("browser-code".into()),
            kind: Set(CredentialKind::BrowserCode.as_db_str().into()),
            expires_at: Set(Some(
                (crate::data::time::now() + chrono::Duration::seconds(CODE_SECONDS)).fixed_offset(),
            )),
            session_issuer_key_id: Set(Some(browser.id)),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .internal()?;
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
        let browser = active_browser(
            &txn,
            pending
                .session_issuer_key_id
                .ok_or(YorishiroError::Unauthenticated)?,
        )
        .await?;
        let user_id = pending.user_id.ok_or(YorishiroError::Unauthenticated)?;
        if browser.tenant_id != pending.tenant_id
            || browser.user_id != Some(user_id)
            || browser.has_root_principal(&txn).await?
        {
            return Err(YorishiroError::Unauthenticated);
        }
        Model::current_context(
            &txn,
            &AuthContext {
                access_key_id: browser.id,
                tenant_id: browser.tenant_id,
                user_id: Some(user_id),
                workspace_id: None,
            },
        )
        .await?;
        let now = crate::data::time::now().fixed_offset();
        let parent_expiry = browser.expires_at.ok_or(YorishiroError::Unauthenticated)?;
        let oauth = if let Some((binding, audience)) = oauth_binding {
            let client = super::refresh::client_of(binding);
            let limit = Self::client_expiry(&txn, client, &pending)
                .await?
                .unwrap_or(parent_expiry);
            let expires_at = Self::new_refresh_expiry(now).min(parent_expiry).min(limit);
            Some((binding, audience, expires_at))
        } else {
            None
        };
        let (expiry, seconds) = super::session_expiry(
            now,
            super::CLIENT_SESSION_SECONDS,
            Some(oauth.map_or(parent_expiry, |(_, _, expires_at)| expires_at)),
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
            Some(
                oauth_binding.map_or(SessionSource::Browser(browser.id), |(_, audience)| {
                    audience.source(browser.id)
                }),
            ),
            tags["oauth_resource"].as_str(),
        )
        .await?;
        let refresh = match oauth {
            Some((binding, audience, expires_at)) => Some(
                Self::issue_refresh(
                    &txn,
                    pending.tenant_id,
                    user_id,
                    session.id,
                    (super::refresh::client_of(binding), tags),
                    audience,
                    expires_at,
                )
                .await?,
            ),
            None => None,
        };
        txn.commit().await.internal()?;
        Ok((session, refresh, seconds))
    }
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
    if !valid_verifier || code.len() != 48 || !code.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(YorishiroError::Unauthenticated);
    }
    let challenge = URL_SAFE_NO_PAD.encode(hash_key(verifier));
    Ok(code_hash(&challenge, code, oauth_binding))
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
