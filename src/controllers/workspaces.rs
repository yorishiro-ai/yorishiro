//! REST routes for workspaces.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::common::WorkspaceIdPath;
use crate::dtos::workspaces::{
    CreateWorkspaceRequest, PutWorkspaceVersioningRequest, WorkspaceDetail,
};
use crate::models::tenancy;
use crate::models::workspace_workspaces;
use crate::models::workspace_workspaces::{WorkspaceRecord, WorkspaceVersioningRecord};

pub(crate) async fn list_workspaces(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<Vec<WorkspaceRecord>>, ApiError> {
    let records = workspace_workspaces::list_for_actor(&ctx.db, &actor).await?;
    Ok(Json(WorkspaceRecord::present_many(records, &ctx).await))
}

async fn create_workspace(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Json(body): Json<CreateWorkspaceRequest>,
) -> Result<Created<WorkspaceRecord>, ApiError> {
    let workspace = tenancy::create_workspace_in_context(&ctx, &auth, body).await?;
    Ok(Created(
        WorkspaceRecord::try_from(workspace)?.present(&ctx).await,
    ))
}

async fn get_workspace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
) -> Result<Json<WorkspaceDetail>, ApiError> {
    Ok(Json(
        workspace_workspaces::detail_for_actor(&ctx, &actor, workspace_id).await?,
    ))
}

async fn update_workspace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
    Json(body): Json<crate::dtos::workspaces::UpdateWorkspaceRequest>,
) -> Result<Json<WorkspaceRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::update_as(&ctx.db, &actor, workspace_id, body)
            .await?
            .present(&ctx)
            .await,
    ))
}

async fn get_workspace_versioning(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
) -> Result<Json<WorkspaceVersioningRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::versioning_for_actor(&ctx, &actor, workspace_id).await?,
    ))
}

async fn put_workspace_versioning(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
    Json(body): Json<PutWorkspaceVersioningRequest>,
) -> Result<Json<WorkspaceVersioningRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::put_versioning_as(&ctx.db, &actor, workspace_id, body.versioning)
            .await?,
    ))
}

pub(crate) async fn delete_workspace(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    tenancy::delete_workspace_as(&ctx.db, &auth, workspace_id).await?;
    Ok(axum::response::NoContent)
}

async fn preview_workspace_deletion(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
) -> Result<Json<crate::dtos::workspaces::WorkspaceDeletionPreview>, ApiError> {
    Ok(Json(
        workspace_workspaces::deletion_preview_for_actor(&ctx, &actor, workspace_id).await?,
    ))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/workspaces")
        .add(
            "/{workspace_id}/inbox/observe",
            aide::axum::routing::post_with(observe_inbox, |op| {
                super::mcp::document_tool(op.id("ObserveWorkspaceInbox"), "observe_workspace_inbox", "Observe the entities of one declared type: counts by category, changes since a previous observation, waits and escalations, due and arrived-but-unopened items, unwatched triggers, waits by addressee, stages with their evidence, and items resting on relations that no longer hold. Name the data fields to read in scope; anything unnamed is not measured.",
                )
            }),
        )
        .add(
            "/",
            aide::axum::routing::get_with(list_workspaces, |op| super::mcp::document_tool(op.id("ListWorkspaces"), "list_workspaces", "List the workspaces the caller can read.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_workspace, |op| super::mcp::document_tool(op.id("CreateWorkspace"), "create_workspace", "Create a workspace.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::get_with(get_workspace, |op| super::mcp::document_tool(op.id("GetWorkspace"), "get_workspace", "Get workspace details, counts, effective entity cap and the embedding in use")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::patch_with(update_workspace, |op| super::mcp::document_tool(op.id("UpdateWorkspace"), "update_workspace", "Update a workspace's resource tags, including its display name (Name). Changing the manual entity cap also needs permission to update the tenant.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::delete_with(delete_workspace, |op| super::mcp::document_tool(op.id("DeleteWorkspace"), "delete_workspace", "Permanently delete a workspace and its data. This cannot be undone, so call preview_delete_workspace first. The tenant's last workspace cannot be deleted.")),
        )
        .add(
            "/{workspace_id}/deletion-preview",
            aide::axum::routing::get_with(preview_workspace_deletion, |op| {
                super::mcp::document_tool(
                    op.id("PreviewDeleteWorkspace"),
                    "preview_delete_workspace",
                    "Show how many entities, relations and schemas delete_workspace would remove and whether it would be refused now, without deleting anything. Deletion cannot be undone.",
                )
            }),
        )
        .add(
            "/{workspace_id}/versioning",
            aide::axum::routing::get_with(get_workspace_versioning, |op| {
                super::mcp::document_tool(
                    op.id("GetWorkspaceVersioning"),
                    "get_workspace_versioning",
                    "Get a workspace's entity versioning state.",
                )
            }),
        )
        .add(
            "/{workspace_id}/versioning",
            aide::axum::routing::put_with(put_workspace_versioning, |op| {
                super::mcp::document_tool(
                    op.id("PutWorkspaceVersioning"),
                    "put_workspace_versioning",
                    "Enable, suspend or resume entity versioning for a workspace. Enabling is one-way; `suspended` keeps history and overwrites the live state.",
                )
            }),
        )
}

async fn observe_inbox(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath<Uuid>>,
    Json(query): Json<workspace_workspaces::inbox::InboxQuery>,
) -> Result<Json<workspace_workspaces::inbox::Inbox>, ApiError> {
    Ok(Json(
        workspace_workspaces::inbox::observe(&ctx, actor, workspace_id, query).await?,
    ))
}
