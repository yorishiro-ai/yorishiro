//! access key model: key shapes and the authenticated context, with issuing, authentication and management in the submodules.

mod authenticate;
mod browser;
mod issue;
mod manage;
mod refresh;

pub(crate) enum SessionSource {
    Password,
    WebPassword,
    AccessKey(Uuid),
    Browser(Uuid),
    McpOAuth(Uuid),
    RestOAuth(Uuid),
}

impl SessionSource {
    const PASSWORD: &str = "password";
    const BROWSER: &str = "browser";
    const MCP_OAUTH: &str = "mcp_oauth";
    const REST_OAUTH: &str = "rest_oauth";

    fn is_oauth(source: Option<&str>) -> bool {
        matches!(source, Some(Self::MCP_OAUTH | Self::REST_OAUTH))
    }

    const fn into_columns(self) -> (&'static str, Option<Uuid>) {
        match self {
            Self::Password | Self::WebPassword => (Self::PASSWORD, None),
            Self::AccessKey(id) => ("access_key", Some(id)),
            Self::Browser(id) => (Self::BROWSER, Some(id)),
            Self::McpOAuth(id) => (Self::MCP_OAUTH, Some(id)),
            Self::RestOAuth(id) => (Self::REST_OAUTH, Some(id)),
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
const CLIENT_SESSION_SECONDS: u32 = 900;
pub(crate) const SESSION_SECONDS_RANGE: std::ops::RangeInclusive<u32> = 900..=129_600;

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
        message: "duration_seconds must be between 900 and 129600".into(),
        details: vec![],
        hint: "omit duration_seconds to use the 12-hour default".into(),
    })
}

pub(crate) fn user_session_seconds(
    requested: Option<u32>,
    configured: Option<i32>,
    is_root: bool,
) -> Result<u32, YorishiroError> {
    if is_root {
        return Ok(requested
            .map(|seconds| session_seconds(Some(seconds)))
            .transpose()?
            .map_or(ROOT_SESSION_SECONDS, |seconds| {
                seconds.min(ROOT_SESSION_SECONDS)
            }));
    }
    let limit = configured.map(u32::try_from).transpose().internal()?;
    let seconds = session_seconds(requested.or(limit))?;
    Ok(limit.map_or(seconds, |limit| seconds.min(limit)))
}

/// Transport-specific credential material. Never format it for logs.
pub enum PresentedCredential<'a> {
    Bearer(&'a str),
    Basic(String),
    WebSession(&'a str),
    McpOAuth(&'a str),
    RestOAuth(&'a str),
}

impl PresentedCredential<'_> {
    pub(crate) fn for_mcp(self) -> Self {
        match self {
            Self::Bearer(value) if value.starts_with("YSMC") => Self::McpOAuth(value),
            Self::RestOAuth(value) => Self::Bearer(value),
            other => other,
        }
    }

    fn hash_and_kind(&self) -> (Vec<u8>, CredentialKind) {
        match self {
            Self::Bearer(value) if value.starts_with("YSIA") => {
                (hash_key(value), CredentialKind::Temporary)
            }
            Self::Bearer(value) if value.starts_with("YSWR") => {
                (hash_key(value), CredentialKind::WorkloadSession)
            }
            Self::Bearer(value) => (hash_key(value), CredentialKind::Legacy),
            Self::Basic(value) => (hash_key(value), CredentialKind::LongTerm),
            Self::WebSession(value) => (hash_key(value), CredentialKind::WebSession),
            Self::McpOAuth(value) => (hash_key(value), CredentialKind::McpOAuth),
            Self::RestOAuth(value) => (hash_key(value), CredentialKind::RestOAuth),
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
        WorkloadSession = "workload_session",
        BrowserCode = "browser_code",
        McpOAuth = "mcp_oauth",
        RestOAuth = "rest_oauth",
        McpRefresh = "mcp_refresh",
    }
}

/// How long a long-term key stays valid: a number of days, or `"unlimited"`.
#[derive(Clone, Copy, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(try_from = "LifetimeInput")]
#[schemars(with = "LifetimeInput")]
pub(crate) enum AccessKeyLifetime {
    /// Inherits the expiry of the issuing delegated credential, if it has one.
    #[default]
    Unlimited,
    Days(u32),
}

/// The longest fixed lifetime, in days.
const MAX_LIFETIME_DAYS: u32 = 36_600;

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum LifetimeInput {
    /// A number of days from 1 to 36600.
    Days(#[schemars(range(min = 1, max = 36600))] u32),
    /// No expiry of its own.
    Word(UnlimitedWord),
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
enum UnlimitedWord {
    #[serde(rename = "unlimited")]
    Unlimited,
}

impl TryFrom<LifetimeInput> for AccessKeyLifetime {
    type Error = String;

    fn try_from(input: LifetimeInput) -> Result<Self, String> {
        match input {
            LifetimeInput::Word(UnlimitedWord::Unlimited) => Ok(Self::Unlimited),
            LifetimeInput::Days(days) if (1..=MAX_LIFETIME_DAYS).contains(&days) => {
                Ok(Self::Days(days))
            }
            LifetimeInput::Days(_) => Err(format!(
                "lifetime must be \"unlimited\" or from 1 to {MAX_LIFETIME_DAYS} days"
            )),
        }
    }
}

impl AccessKeyLifetime {
    fn duration(self) -> Option<chrono::Duration> {
        match self {
            Self::Unlimited => None,
            Self::Days(days) => Some(chrono::Duration::days(i64::from(days))),
        }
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
    pub identity_kind: &'static str,
    /// How the credential works: `long_term`, `temporary`, `web_session`, `workload_session`, `mcp_oauth`, `rest_oauth` or `legacy`.
    pub credential_kind: String,
    /// How a session was obtained, such as `password`, `access_key` or `workload_oidc`; absent for long-term keys.
    pub session_source: Option<String>,
    /// The key or session this session was issued from, when there is one.
    pub session_issuer_key_id: Option<Uuid>,
    /// The workload role a workload session was issued for.
    pub workload_role_id: Option<Uuid>,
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
        let key = Entity::find_by_id(presented.access_key_id)
            .one(conn)
            .await
            .internal()?
            .filter(|key| {
                key.is_active()
                    && key.tenant_id == presented.tenant_id
                    && key.user_id == presented.user_id
            })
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

    pub(crate) fn grant_metadata(&self) -> KeyGrant {
        KeyGrant {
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
            identity_kind: if self.user_id.is_some() {
                "user"
            } else {
                "service"
            },
            credential_kind: self.kind.clone(),
            session_source: self.session_source.clone(),
            session_issuer_key_id: self.session_issuer_key_id,
            workload_role_id: self.workload_role_id,
        }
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
