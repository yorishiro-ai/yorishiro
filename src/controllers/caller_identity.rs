use axum::Json;
use axum::extract::State;
use loco_rs::app::AppContext;

use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::caller_identity::CallerIdentityResponse;
use crate::models::tenancy::LoginWorkspace;

async fn get_caller_identity(
    State(app): State<AppContext>,
    AuthContext(ctx): AuthContext,
) -> Result<Json<CallerIdentityResponse>, super::ApiError> {
    Ok(Json(
        crate::models::iam::access::identity(&app.db, &ctx)
            .await?
            .into(),
    ))
}

async fn discover_workspaces(
    State(app): State<AppContext>,
    AuthContext(ctx): AuthContext,
) -> Result<Json<Vec<LoginWorkspace>>, super::ApiError> {
    Ok(Json(
        crate::models::tenancy::discover_workspaces(&app.db, &ctx).await?,
    ))
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/caller-identity")
        .add(
            "/",
            aide::axum::routing::get_with(get_caller_identity, |op| {
                super::mcp::document_tool(
                    op.id("GetCallerIdentity"),
                    "get_caller_identity",
                    "Get the caller's identity, tenant and selected workspace.",
                )
            }),
        )
}

pub(crate) fn discover_routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/discover-workspaces")
        .add(
            "/",
            aide::axum::routing::get_with(discover_workspaces, |op| {
                super::mcp::document_tool(
                    op.id("DiscoverWorkspaces"),
                    "discover_workspaces",
                    "Discover the workspaces the caller can view.",
                )
            }),
        )
}
