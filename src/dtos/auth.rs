use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
pub struct SignupRequest {
    /// The email the new tenant root signs in with.
    pub email: String,
    pub password: String,
    /// Tags for the new account; `Name` is its display name, and the tenant takes it as its name.
    #[serde(default)]
    pub resource_tags: std::collections::BTreeMap<String, String>,
    /// Legacy display name; sent as the `Name` tag instead.
    #[serde(default)]
    #[schemars(skip)]
    pub display_name: Option<String>,
}

impl SignupRequest {
    pub fn take_resource_tags(&mut self) -> std::collections::BTreeMap<String, String> {
        crate::dtos::legacy::name_into_tags(
            &mut self.resource_tags,
            "display_name",
            self.display_name.take(),
        );
        std::mem::take(&mut self.resource_tags)
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct SignupResponse {
    pub user_id: Uuid,
    pub email: String,
    pub tenant_id: Uuid,
    pub next_step: &'static str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct RootLoginRequest {
    pub email: String,
    pub password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub struct TenantLoginRequest {
    pub tenant_id: Uuid,
    pub user_name: String,
    pub password: String,
    /// Requested lifetime in seconds (900 to 129600).
    /// Defaults to the IAM user's configured lifetime, or 12 hours if unset.
    /// The request cannot exceed an administrator-set lifetime.
    pub duration_seconds: Option<u32>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct LoginResponse {
    /// The freshly issued access key's plaintext, sent as `Authorization: Bearer <access_key>`.
    /// A tenant root sign-in returns a key with full tenant access; create keys for IAM-limited users for routine work.
    /// Shown only in this response: only its hash is ever persisted, so it cannot be recovered afterward.
    pub access_key: String,
    pub access_key_id: Uuid,
    pub tenant_id: Uuid,
    pub user_id: Uuid,
    pub expires_in: u32,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SessionCredentialParts {
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
}

impl TryFrom<&crate::models::access_keys::CreatedTenantAccessKey> for SessionCredentialParts {
    type Error = crate::error::YorishiroError;

    fn try_from(
        session: &crate::models::access_keys::CreatedTenantAccessKey,
    ) -> Result<Self, Self::Error> {
        use crate::error::OptionExt;

        let (access_key_id, secret_access_key, session_token) = session
            .parts()
            .or_internal("issued session is missing credential parts")?;
        Ok(Self {
            access_key_id: access_key_id.into(),
            secret_access_key: secret_access_key.into(),
            session_token: session_token.into(),
        })
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WebTenantLoginRequest {
    pub(crate) tenant_id: Uuid,
    pub(crate) user_name: String,
    pub(crate) password: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WebLoginResponse {
    pub(crate) tenant_id: Uuid,
    pub(crate) user_id: Uuid,
    pub(crate) expires_in: u32,
}
