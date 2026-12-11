use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[derive(schemars::JsonSchema)]
pub(crate) struct DisableTenantRequest {
    /// Explicitly confirms the authenticated administrator's tenant UUID.
    pub(crate) confirmed_tenant_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateTenantRequest {
    pub(crate) name: Option<String>,
    /// Set the manual workspace cap; null clears it and omission leaves it unchanged.
    #[serde(default)]
    pub(crate) max_workspaces: crate::dtos::common::NullableUpdate<i32>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct TenantRecord {
    #[serde(rename = "tenant_id")]
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) max_workspaces: Option<i32>,
    pub(crate) created_at: chrono::DateTime<crate::data::time::Timezone>,
}

impl TenantRecord {
    pub(crate) fn render(
        ctx: &loco_rs::app::AppContext,
        tenant: crate::models::tenant_tenants::Model,
    ) -> Self {
        Self {
            id: tenant.id,
            name: tenant.name,
            max_workspaces: tenant.max_workspaces,
            created_at: crate::data::time::render(ctx, &tenant.created_at),
        }
    }
}
