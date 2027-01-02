//! A workspace's own embedding provider assignment.
//!
//! A workspace that wants its vectors produced by a different backend than the deployment default (its own node, a different OpenAI-compatible endpoint) configures one here.
//! A workspace with none configured keeps using the deployment default, so an existing deployment is unaffected until an operator sets one.

use crate::controllers::ApiError;
use crate::controllers::middleware::access_log::noted;
use crate::controllers::openapi::Routes;
use crate::edition::ee::controllers::middleware::auth::WorkspaceAuthenticated;
use crate::error::YorishiroError;
use crate::models::iam::policy::Action;
use axum::Json;
use axum::extract::State;
use loco_rs::app::AppContext;

use crate::edition::ee::dtos::embedding::SetEmbeddingKeyRequest;
use crate::edition::ee::models::workspace_embedding_keys::{self, EmbeddingKeyDescription};

/// `PUT /api/workspace/embedding-provider`
async fn set_embedding_key(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(auth_ctx): WorkspaceAuthenticated,
    Json(body): Json<SetEmbeddingKeyRequest>,
) -> Result<axum::response::NoContent, ApiError> {
    workspace_embedding_keys::configure(&ctx, &auth_ctx, body).await?;
    noted(
        Action::UpdateWorkspaceEmbeddingProvider,
        &serde_json::json!({"workspace_id": auth_ctx.workspace_id}),
    );
    Ok(axum::response::NoContent)
}

/// `GET /api/workspace/embedding-provider`
async fn get_embedding_key(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(auth_ctx): WorkspaceAuthenticated,
) -> Result<Json<EmbeddingKeyDescription>, ApiError> {
    let described = workspace_embedding_keys::describe_as(&ctx.db, &auth_ctx)
        .await?
        .ok_or_else(|| {
            YorishiroError::not_found("no embedding provider configured for this workspace")
        })?;
    Ok(Json(described))
}

/// `DELETE /api/workspace/embedding-provider`
async fn delete_embedding_key(
    State(ctx): State<AppContext>,
    WorkspaceAuthenticated(auth_ctx): WorkspaceAuthenticated,
) -> Result<axum::response::NoContent, ApiError> {
    workspace_embedding_keys::remove(&ctx, &auth_ctx).await?;
    Ok(axum::response::NoContent)
}

pub fn routes() -> Routes {
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("api/workspace")
        .add(
            "/embedding-provider",
            aide::axum::routing::put_with(set_embedding_key, |op| {
                crate::controllers::mcp::document_tool(op.id("UpdateWorkspaceEmbeddingProvider"), "update_workspace_embedding_provider", "Set the workspace's embedding provider. The endpoint is tested with sample text before saving. Any change other than query_instruction queues a reindex automatically.")
            }),
        )
        .add(
            "/embedding-provider",
            aide::axum::routing::get_with(get_embedding_key, |op| {
                crate::controllers::mcp::document_tool(op.id("GetWorkspaceEmbeddingProvider"), "get_workspace_embedding_provider", "Read the workspace's embedding provider settings without its secret. Returns not found when the workspace uses the deployment default.")
            }),
        )
}

/// Removal stays available when the licence lapses, so a tenant can always take its stored API key back.
pub fn removal_routes() -> Routes {
    // REST serves the removal without a licence, but `gated` withholds its MCP tool with the rest.
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("api/workspace")
        .add(
            "/embedding-provider",
            aide::axum::routing::delete_with(delete_embedding_key, |op| {
                crate::controllers::mcp::document_tool(op.id("DeleteWorkspaceEmbeddingProvider"), "delete_workspace_embedding_provider", "Remove the workspace's embedding provider override and queue a reindex with the deployment default.")
            }),
        )
}
