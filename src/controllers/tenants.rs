use axum::Json;
use axum::extract::State;
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::tenants::DisableTenantRequest;
use crate::models::tenant_tenants::retirement;

async fn detail(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<crate::dtos::tenants::TenantRecord>, ApiError> {
    let tenant = crate::models::tenant_tenants::detail_as(&ctx.db, &actor).await?;
    Ok(Json(crate::dtos::tenants::TenantRecord::render(
        &ctx, tenant,
    )))
}

async fn update(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(input): Json<crate::dtos::tenants::UpdateTenantRequest>,
) -> Result<Json<crate::dtos::tenants::TenantRecord>, ApiError> {
    let tenant = crate::models::tenant_tenants::update_as(&ctx.db, &actor, input).await?;
    Ok(Json(crate::dtos::tenants::TenantRecord::render(
        &ctx, tenant,
    )))
}

async fn inventory(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<retirement::RetirementInventory>, ApiError> {
    Ok(Json(retirement::inventory_as(&ctx.db, &actor).await?))
}

async fn disable(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<DisableTenantRequest>,
) -> Result<axum::response::NoContent, ApiError> {
    retirement::disable_as(&ctx.db, &actor, body.confirmed_tenant_id).await?;
    Ok(axum::response::NoContent)
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/tenants/current")
        .add(
            "/",
            aide::axum::routing::get_with(detail, |op| {
                super::mcp::document_tool(
                    op.id("GetTenant"),
                    "get_tenant",
                    "Get the current tenant.",
                )
            }),
        )
        .add(
            "/",
            aide::axum::routing::patch_with(update, |op| {
                super::mcp::document_tool(
                    op.id("UpdateTenant"),
                    "update_tenant",
                    "Update the tenant's resource tags (including the display name Name) or manual workspace cap.",
                )
            }),
        )
        .add(
            "/retirement",
            aide::axum::routing::get_with(inventory, |op| {
                super::mcp::document_tool(
                    op.id("GetTenantRetirementInventory"),
                    "get_tenant_retirement_inventory",
                    "Inspect what retiring the tenant would remove, without changing data.",
                )
            }),
        )
        .add(
            "/disable",
            aide::axum::routing::post_with(disable, |op| {
                super::mcp::document_tool(
                    op.id("DisableTenant"),
                    "disable_tenant",
                    "Disable the current tenant, cancel its work and revoke all its credentials, including yours. Only the tenant root can do this. No tool or API re-enables it; an operator can with the enable_tenant task. Data is kept, except workspace embedding provider keys.",
                )
            }),
        )
}
