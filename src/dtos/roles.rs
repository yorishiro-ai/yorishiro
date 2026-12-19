use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRole {
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) subject: String,
    pub(crate) public_key_pem: String,
    pub(crate) policy: serde_json::Value,
    /// How long its sessions last, from 3600 to 43200 seconds; 3600 when omitted.
    pub(crate) session_seconds: Option<u32>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct RoleRecord {
    pub(crate) role_id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) subject: String,
    pub(crate) session_seconds: Option<i32>,
}

impl From<crate::models::iam_roles::Model> for RoleRecord {
    fn from(role: crate::models::iam_roles::Model) -> Self {
        Self {
            role_id: role.id,
            tenant_id: role.tenant_id,
            issuer: role.issuer,
            audience: role.audience,
            subject: role.subject,
            session_seconds: role.session_seconds,
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkloadTokenRequest {
    pub(crate) role_id: Uuid,
    pub(crate) assertion: String,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WorkloadTokenResponse {
    pub(crate) access_token: String,
    pub(crate) session_id: Uuid,
    pub(crate) token_type: &'static str,
    pub(crate) expires_in: u32,
}
