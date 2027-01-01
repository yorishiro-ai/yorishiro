use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRole {
    /// Trust policy with Version 2012-10-17. Each Statement needs Effect, an HTTPS issuer in Principal.Federated, Action sts:AssumeRoleWithWebIdentity, and `StringEquals` conditions on `<issuer host>:aud` and `<issuer host>:sub`.
    pub(crate) assume_role_policy: serde_json::Value,
    /// RSA public key in PEM form (BEGIN PUBLIC KEY).
    pub(crate) public_key_pem: String,
    /// Permission policy document with Version 2012-10-17 and Statement.
    pub(crate) policy: serde_json::Value,
    /// Session lifetime in seconds, from 3600 to 43200.
    pub(crate) session_seconds: Option<u32>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct RoleRecord {
    pub(crate) role_id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) assume_role_policy: serde_json::Value,
    pub(crate) session_seconds: Option<i32>,
}

impl From<crate::models::iam_roles::Model> for RoleRecord {
    fn from(role: crate::models::iam_roles::Model) -> Self {
        Self {
            role_id: role.id,
            tenant_id: role.tenant_id,
            assume_role_policy: role.assume_role_policy.unwrap_or_default(),
            session_seconds: role.session_seconds,
        }
    }
}
