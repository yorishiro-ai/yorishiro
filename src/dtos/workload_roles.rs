use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateWorkloadRole {
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) subject: String,
    pub(crate) public_key_pem: String,
    pub(crate) policy: serde_json::Value,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WorkloadRoleRecord {
    pub(crate) role_id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) issuer: String,
    pub(crate) audience: String,
    pub(crate) subject: String,
}

impl From<crate::models::iam_workload_roles::Model> for WorkloadRoleRecord {
    fn from(role: crate::models::iam_workload_roles::Model) -> Self {
        Self {
            role_id: role.id,
            tenant_id: role.tenant_id,
            issuer: role.issuer,
            audience: role.audience,
            subject: role.subject,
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
