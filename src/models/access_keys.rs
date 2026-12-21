//! access key model: key shapes and the authenticated context, with issuing, authentication and management in the submodules.

mod authenticate;
mod browser;
mod issue;
mod manage;
mod refresh;
pub(crate) mod secret;
pub(crate) mod sigv4;

pub(crate) enum SessionSource {
    Password,
    WebPassword,
    AccessKey(Uuid),
    Browser(Uuid),
    McpOAuth(Uuid),
    RestOAuth(Uuid),
}

db_enum! {
    /// The stored `session_source` value, without the key that issued the session.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum SessionSourceKind {
        Password = "password",
        AccessKey = "access_key",
        Browser = "browser",
        McpOAuth = "mcp_oauth",
        RestOAuth = "rest_oauth",
    }
}

impl SessionSourceKind {
    /// The stored source, or `None` when the row has none or a value this build does not know.
    pub(crate) fn of(stored: Option<&str>) -> Option<Self> {
        stored.and_then(Self::from_db_str)
    }

    pub(crate) const fn is_oauth(self) -> bool {
        matches!(self, Self::McpOAuth | Self::RestOAuth)
    }
}

impl SessionSource {
    const fn into_columns(self) -> (SessionSourceKind, Option<Uuid>) {
        match self {
            Self::Password | Self::WebPassword => (SessionSourceKind::Password, None),
            Self::AccessKey(id) => (SessionSourceKind::AccessKey, Some(id)),
            Self::Browser(id) => (SessionSourceKind::Browser, Some(id)),
            Self::McpOAuth(id) => (SessionSourceKind::McpOAuth, Some(id)),
            Self::RestOAuth(id) => (SessionSourceKind::RestOAuth, Some(id)),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum OAuthAudience {
    Mcp,
    Rest,
}

impl OAuthAudience {
    const fn source(self, issuer: Uuid) -> SessionSource {
        match self {
            Self::Mcp => SessionSource::McpOAuth(issuer),
            Self::Rest => SessionSource::RestOAuth(issuer),
        }
    }
}

use aws_lc_rs::digest::{SHA256, digest};
use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, FromQueryResult, QueryOrder};

use crate::db::DbHandle;
use crate::error::{ResultExt, YorishiroError};
use crate::models::db_enum::db_enum;

const KEY_PREFIX_LENGTH: usize = 12;
const KEY_SECRET_LENGTH: usize = 48;
pub(crate) const DEFAULT_SESSION_SECONDS: u32 = 12 * 3600;
pub(crate) const ROOT_SESSION_SECONDS: u32 = 3600;
const CLIENT_SESSION_SECONDS: u32 = 15 * 60;
pub(crate) const SESSION_SECONDS_RANGE: std::ops::RangeInclusive<u32> =
    CLIENT_SESSION_SECONDS..=36 * 3600;
pub(crate) const IAM_USER_SESSION_SECONDS_RANGE: std::ops::RangeInclusive<i32> =
    60 * 60..=90 * 24 * 60 * 60;

pub(crate) fn session_expiry(
    now: chrono::DateTime<chrono::FixedOffset>,
    seconds: u32,
    parent_expiry: Option<chrono::DateTime<chrono::FixedOffset>>,
) -> (chrono::DateTime<chrono::FixedOffset>, u32) {
    let requested = now + chrono::Duration::seconds(i64::from(seconds));
    let expires_at = parent_expiry.map_or(requested, |parent| requested.min(parent));
    let remaining = u32::try_from((expires_at - now).num_seconds()).unwrap_or(0);
    (expires_at, remaining)
}

pub(crate) fn session_seconds(requested: Option<u32>) -> Result<u32, YorishiroError> {
    let seconds = requested.unwrap_or(DEFAULT_SESSION_SECONDS);
    if SESSION_SECONDS_RANGE.contains(&seconds) {
        return Ok(seconds);
    }
    Err(YorishiroError::ValidationFailed {
        message: format!(
            "duration_seconds must be between {} and {}",
            SESSION_SECONDS_RANGE.start(),
            SESSION_SECONDS_RANGE.end()
        ),
        details: vec![],
        hint: "omit duration_seconds to use the default lifetime".into(),
    })
}

pub(crate) fn user_session_seconds(
    requested: Option<u32>,
    configured: Option<i32>,
    is_root: bool,
) -> Result<u32, YorishiroError> {
    if is_root {
        return Ok(ROOT_SESSION_SECONDS);
    }
    let limit = configured.map(u32::try_from).transpose().internal()?;
    match requested {
        None => Ok(limit.unwrap_or(DEFAULT_SESSION_SECONDS)),
        Some(seconds) => {
            let seconds = session_seconds(Some(seconds))?;
            Ok(limit.map_or(seconds, |limit| seconds.min(limit)))
        }
    }
}

/// Transport-specific credential material. Never format it for logs.
pub enum PresentedCredential<'a> {
    Bearer(&'a str),
    Basic(String),
    WebSession(&'a str),
    McpOAuth(&'a str),
    RestOAuth(&'a str),
    /// An `AWS4-HMAC-SHA256` Authorization header value, scheme included.
    SigV4(&'a str),
}

impl PresentedCredential<'_> {
    pub(crate) fn for_mcp(self) -> Self {
        match self {
            Self::Bearer(value) if value.starts_with("YSMC") => Self::McpOAuth(value),
            Self::RestOAuth(value) => Self::Bearer(value),
            other => other,
        }
    }

    /// The hash of the session token this credential presents, when it carries one.
    ///
    /// A temporary credential is `id_secret_token`; a legacy two-part one ends
    /// with its secret, and its row has no token hash to match.
    pub(crate) fn session_token_hash(&self) -> Option<Vec<u8>> {
        match self {
            Self::Bearer(value)
            | Self::WebSession(value)
            | Self::McpOAuth(value)
            | Self::RestOAuth(value) => value.rsplit_once('_').map(|(_, token)| hash_key(token)),
            Self::Basic(_) | Self::SigV4(_) => None,
        }
    }

    fn hash_and_kind(&self) -> (Vec<u8>, CredentialKind) {
        match self {
            Self::Bearer(value) if value.starts_with("YSIA") => {
                (hash_key(value), CredentialKind::Temporary)
            }
            Self::Bearer(value) => (hash_key(value), CredentialKind::Legacy),
            Self::Basic(value) => (hash_key(value), CredentialKind::LongTerm),
            Self::WebSession(value) => (hash_key(value), CredentialKind::WebSession),
            Self::McpOAuth(value) => (hash_key(value), CredentialKind::McpOAuth),
            Self::RestOAuth(value) => (hash_key(value), CredentialKind::RestOAuth),
            // A signed request resolves its key by prefix before this runs.
            Self::SigV4(_) => (Vec::new(), CredentialKind::Temporary),
        }
    }
}

db_enum! {
    /// Who a credential acts as.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum IdentityKind {
        User = "user",
        Service = "service",
    }
}

impl IdentityKind {
    pub(crate) const fn of(user_id: Option<Uuid>) -> Self {
        match user_id {
            Some(_) => Self::User,
            None => Self::Service,
        }
    }
}

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum CredentialKind {
        Legacy = "legacy",
        LongTerm = "long_term",
        Temporary = "temporary",
        WebSession = "web_session",
        BrowserCode = "browser_code",
        McpOAuth = "mcp_oauth",
        RestOAuth = "rest_oauth",
        McpRefresh = "mcp_refresh",
    }
}

/// The request header that names the workspace a request acts on.
pub const WORKSPACE_HEADER: &str = "x-workspace-id";

/// Secret-free grant metadata for credential administration.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub struct KeyGrant {
    pub state: KeyState,
    pub expires_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub revoked_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub enabled: bool,
    pub tenant_id: Uuid,
    pub user_id: Option<Uuid>,
    pub identity_kind: IdentityKind,
    /// How the credential works: `long_term`, `temporary`, `web_session`, `mcp_oauth`, `rest_oauth` or `legacy`.
    pub credential_kind: CredentialKind,
    /// How a session was obtained, such as `password`, `access_key` or an OAuth source; absent for long-term keys.
    pub session_source: Option<SessionSourceKind>,
    /// The key or session this session was issued from, when there is one.
    pub session_issuer_key_id: Option<Uuid>,
    /// The IAM role a role session was issued for.
    pub role_id: Option<Uuid>,
}

impl Model {
    pub(crate) async fn is_root_credential(
        conn: &impl ConnectionTrait,
        id: Uuid,
    ) -> Result<bool, YorishiroError> {
        let key = Entity::find_by_id(id)
            .one(conn)
            .await
            .internal()?
            .filter(Self::is_active)
            .ok_or(YorishiroError::Unauthenticated)?;
        key.has_root_principal(conn).await
    }

    pub(crate) async fn has_root_principal(
        &self,
        conn: &impl ConnectionTrait,
    ) -> Result<bool, YorishiroError> {
        match self.user_id {
            Some(user_id) => {
                crate::models::iam_tenant_roots::Model::contains(conn, self.tenant_id, user_id)
                    .await
            }
            None => Ok(false),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.revoked_at.is_none()
            && self.enabled
            && self
                .expires_at
                .is_none_or(|expires| expires > crate::data::time::now())
    }

    pub(crate) async fn current_context(
        conn: &impl ConnectionTrait,
        presented: &AuthContext,
    ) -> Result<AuthContext, YorishiroError> {
        use crate::models::_entities::access_keys::Column;
        // The tenant and the revocation state are scoped in SQL as well as checked below:
        // without RLS (SQLite) another tenant's row would otherwise be materialized first.
        let key = Entity::find_by_id(presented.access_key_id)
            .filter(Column::TenantId.eq(presented.tenant_id))
            .filter(Column::RevokedAt.is_null())
            .filter(Column::Enabled.eq(true))
            .one(conn)
            .await
            .internal()?
            .filter(|key| key.is_active() && key.user_id == presented.user_id)
            .ok_or(YorishiroError::Unauthenticated)?;
        if let Some(workspace_id) = presented.workspace_id {
            crate::models::iam::access::require_tenant_workspace(conn, key.tenant_id, workspace_id)
                .await?;
        }
        AuthContext {
            access_key_id: key.id,
            workspace_id: presented.workspace_id,
            tenant_id: key.tenant_id,
            user_id: key.user_id,
        }
        .with_current_membership(conn)
        .await
    }

    pub(crate) fn grant_metadata(&self) -> Result<KeyGrant, YorishiroError> {
        Ok(KeyGrant {
            state: if self.revoked_at.is_some() {
                KeyState::Revoked
            } else if !self.enabled {
                KeyState::Disabled
            } else if !self.is_active() {
                KeyState::Expired
            } else {
                KeyState::Active
            },
            expires_at: self.expires_at,
            revoked_at: self.revoked_at,
            enabled: self.enabled,
            tenant_id: self.tenant_id,
            user_id: self.user_id,
            identity_kind: IdentityKind::of(self.user_id),
            credential_kind: CredentialKind::from_db_str(&self.kind).ok_or_else(|| {
                YorishiroError::Internal(
                    format!("unknown credential kind in database: {}", self.kind).into(),
                )
            })?,
            session_source: SessionSourceKind::of(self.session_source.as_deref()),
            session_issuer_key_id: self.session_issuer_key_id,
            role_id: self.role_id,
        })
    }
}

db_enum! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum KeyState {
        Active = "active",
        Revoked = "revoked",
        Disabled = "disabled",
        Expired = "expired",
    }
}

/// The workspace, tenant and user resolved by access key authentication.
#[derive(Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "each field names the resource it identifies"
)]
pub struct AuthContext {
    pub access_key_id: Uuid,
    pub workspace_id: Option<Uuid>,
    pub tenant_id: Uuid,
    /// The human user this key was issued for, if any.
    pub user_id: Option<Uuid>,
}

impl AuthContext {
    /// The YRN of the calling access key.
    #[must_use]
    pub fn yrn(&self) -> String {
        crate::models::iam::names::access_key_yrn(self.tenant_id, self.access_key_id)
    }

    /// The YRN of the selected workspace, if one is selected.
    #[must_use]
    pub fn workspace_yrn(&self) -> Option<String> {
        self.workspace_id.map(|workspace_id| {
            crate::models::iam::policy::Resource::Workspace {
                tenant_id: self.tenant_id,
                workspace_id,
            }
            .yrn()
        })
    }

    /// Requests already authenticated may finish; later authentications read the committed membership.
    pub(crate) async fn with_current_membership(
        mut self,
        conn: &impl ConnectionTrait,
    ) -> Result<Self, YorishiroError> {
        crate::models::tenant_tenants::Model::require_active(conn, self.tenant_id).await?;
        if let Some(user_id) = self.user_id
            && !crate::models::tenant_memberships::is_member(conn, self.tenant_id, user_id).await?
        {
            return Err(YorishiroError::Unauthenticated);
        }
        if self.workspace_id.is_none() {
            self.workspace_id = Self::sole_workspace(conn, self.tenant_id).await?;
        }
        Ok(self)
    }

    /// The tenant's only workspace, which a request without a selection acts on; `None` when the tenant has several.
    async fn sole_workspace(
        conn: &impl ConnectionTrait,
        tenant_id: Uuid,
    ) -> Result<Option<Uuid>, YorishiroError> {
        use crate::models::_entities::workspace_workspaces::{Column, Entity};
        use sea_orm::QuerySelect;
        let ids: Vec<Uuid> = Entity::find()
            .select_only()
            .column(Column::Id)
            .filter(Column::TenantId.eq(tenant_id))
            .limit(2)
            .into_tuple()
            .all(conn)
            .await
            .internal()?;
        Ok(match ids.as_slice() {
            [only] => Some(*only),
            _ => None,
        })
    }

    /// Requires the authorization or authentication flow to have resolved a workspace.
    pub fn require_workspace(&self) -> Result<Uuid, YorishiroError> {
        self.workspace_id
            .ok_or_else(|| YorishiroError::ValidationFailed {
                message: "this operation requires a workspace".into(),
                details: Vec::new(),
                hint: format!("select a workspace with workspace_id or {WORKSPACE_HEADER}"),
            })
    }
}

/// The fields `update_access_key` may change; `None` leaves a field as it is.
pub(crate) struct AccessKeyChange {
    pub(crate) resource_tags: std::collections::BTreeMap<String, Option<String>>,
    pub(crate) enabled: Option<bool>,
}

pub struct CreatedAccessKey {
    pub id: Uuid,
    pub(crate) grant: KeyGrant,
    pub(crate) key_prefix: String,
    pub(crate) resource_tags: serde_json::Value,
    pub(crate) created_at: chrono::DateTime<chrono::FixedOffset>,
    pub plaintext: String,
}

/// A freshly issued key for a tenant.
/// The plaintext exists only here: only its hash is stored.
pub struct CreatedTenantAccessKey {
    pub id: Uuid,
    pub plaintext: String,
}

impl CreatedTenantAccessKey {
    /// Returns the public ID, secret and token for a three-part session.
    #[must_use]
    pub fn parts(&self) -> Option<(&str, &str, &str)> {
        let (id, rest) = self.plaintext.split_once('_')?;
        let (secret, token) = rest.split_once('_')?;
        (!id.is_empty() && !secret.is_empty() && !token.is_empty() && !token.contains('_'))
            .then_some((id, secret, token))
    }
}

/// Hashes a presented key into the form stored in `access_keys.key_hash`.
#[must_use]
pub fn hash_key(raw: &str) -> Vec<u8> {
    digest(&SHA256, raw.as_bytes()).as_ref().to_vec()
}

/// Generates the shared credential format; only the hash is persisted.
pub(crate) fn generate_key() -> (String, String) {
    let prefix = format!("ysr_{}", loco_rs::hash::random_string(KEY_PREFIX_LENGTH));
    let secret = loco_rs::hash::random_string(KEY_SECRET_LENGTH);
    let plaintext = format!("{prefix}_{secret}");
    (prefix, plaintext)
}

pub use crate::models::_entities::access_keys::{ActiveModel, Entity, Model};
pub(crate) type IdentityAccessKeys = Entity;

#[loco_rs::prelude::async_trait]
impl ActiveModelBehavior for ActiveModel {
    async fn before_save<C>(self, _db: &C, insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        let mut this = self;
        crate::models::stamped::stamp!(this, insert, id);
        this.created_at = crate::db::stamped_created_at(insert, this.created_at);
        if insert && this.kind.is_not_set() {
            this.kind = ActiveValue::Set(CredentialKind::Legacy.as_db_str().into());
        }
        Ok(this)
    }
}
