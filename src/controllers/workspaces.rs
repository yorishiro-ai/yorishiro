//! REST routes for workspaces.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, State};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::common::WorkspaceIdPath;
use crate::dtos::workspaces::{
    CreateWorkspaceRequest, PutWorkspacePolicyRequest, PutWorkspaceVersioningRequest,
    WorkspaceDetail, WorkspacePolicyRecord,
};
use crate::models::tenancy;
use crate::models::workspace_workspaces;
use crate::models::workspace_workspaces::{WorkspaceRecord, WorkspaceVersioningRecord};

pub(crate) async fn list_workspaces(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<Vec<WorkspaceRecord>>, ApiError> {
    let records = workspace_workspaces::list_for_actor(&ctx.db, &actor).await?;
    Ok(Json(WorkspaceRecord::present_many(records, &ctx).await?))
}

async fn create_workspace(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Json(body): Json<CreateWorkspaceRequest>,
) -> Result<Created<WorkspaceRecord>, ApiError> {
    let workspace = tenancy::create_workspace_in_context(&ctx, &auth, body).await?;
    Ok(Created(
        WorkspaceRecord::try_from(workspace)?
            .present_committed(&ctx)
            .await,
    ))
}

async fn get_workspace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
) -> Result<Json<WorkspaceDetail>, ApiError> {
    Ok(Json(
        workspace_workspaces::detail_for_actor(&ctx, &actor, workspace_id).await?,
    ))
}

async fn update_workspace(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
    Json(body): Json<crate::dtos::workspaces::UpdateWorkspaceRequest>,
) -> Result<Json<WorkspaceRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::update_as(&ctx.db, &actor, workspace_id, body)
            .await?
            .present_committed(&ctx)
            .await,
    ))
}

async fn get_workspace_versioning(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
) -> Result<Json<WorkspaceVersioningRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::versioning_for_actor(&ctx, &actor, workspace_id).await?,
    ))
}

async fn put_workspace_versioning(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
    Json(body): Json<PutWorkspaceVersioningRequest>,
) -> Result<Json<WorkspaceVersioningRecord>, ApiError> {
    Ok(Json(
        workspace_workspaces::put_versioning_as(&ctx.db, &actor, workspace_id, body.versioning)
            .await?,
    ))
}

async fn get_workspace_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
) -> Result<Json<WorkspacePolicyRecord>, ApiError> {
    let document =
        workspace_workspaces::resource_policy_for_actor(&ctx.db, &actor, workspace_id).await?;
    Ok(Json(WorkspacePolicyRecord {
        workspace_id,
        document,
    }))
}

async fn put_workspace_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
    Json(body): Json<PutWorkspacePolicyRequest>,
) -> Result<Json<WorkspacePolicyRecord>, ApiError> {
    let document =
        workspace_workspaces::put_resource_policy_as(&ctx.db, &actor, workspace_id, body.document)
            .await?;
    Ok(Json(WorkspacePolicyRecord {
        workspace_id,
        document,
    }))
}

async fn delete_workspace_policy(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
) -> Result<axum::response::NoContent, ApiError> {
    workspace_workspaces::delete_resource_policy_as(&ctx.db, &actor, workspace_id).await?;
    Ok(axum::response::NoContent)
}

pub(crate) async fn delete_workspace(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
) -> Result<axum::response::NoContent, ApiError> {
    tenancy::delete_workspace_as(&ctx.db, &auth, workspace_id).await?;
    Ok(axum::response::NoContent)
}

async fn preview_workspace_deletion(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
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
                super::mcp::document_tool(op.id("ObserveWorkspaceInbox"), "observe_workspace_inbox", "Summarize the work outstanding on one entity type. Only the data fields named in scope are measured. At most 1,000 entities are analyzed; snapshot.exact is false beyond that.",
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
            aide::axum::routing::get_with(get_workspace, |op| super::mcp::document_tool(op.id("GetWorkspace"), "get_workspace", "Get one workspace.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::patch_with(update_workspace, |op| super::mcp::document_tool(op.id("UpdateWorkspace"), "update_workspace", "Update a workspace's resource tags, including its display name (Name). Changing the manual entity cap also needs permission to update the tenant.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::delete_with(delete_workspace, |op| super::mcp::document_tool(op.id("DeleteWorkspace"), "delete_workspace", "Permanently delete a workspace and all its data; call preview_delete_workspace first. Refused for the tenant's last workspace or while schema forks still reference it.")),
        )
        .add(
            "/{workspace_id}/deletion-preview",
            aide::axum::routing::get_with(preview_workspace_deletion, |op| {
                super::mcp::document_tool(
                    op.id("PreviewDeleteWorkspace"),
                    "preview_delete_workspace",
                    "Preview delete_workspace without deleting anything. Schema forks are not checked and can still make the delete fail.",
                )
            }),
        )
        .add(
            "/{workspace_id}/policy",
            aide::axum::routing::get_with(get_workspace_policy, |op| {
                super::mcp::document_tool(
                    op.id("GetWorkspacePolicy"),
                    "get_workspace_policy",
                    "Get a workspace's resource policy. Not found when it has none.",
                )
            }),
        )
        .add(
            "/{workspace_id}/policy",
            aide::axum::routing::put_with(put_workspace_policy, |op| {
                super::mcp::document_tool(
                    op.id("PutWorkspacePolicy"),
                    "put_workspace_policy",
                    "Replace a workspace's resource policy, which grants or denies principals access to this workspace beside their identity policies. A document holds Version 2012-10-17 and Statement (Effect, Principal, Action or NotAction, Resource). Principal is * (every authenticated principal of this tenant) or a user yrn:iam:<tenant_id>:user/<name>. Resource is * or this workspace's YRN. An explicit Deny wins, except over the tenant root.",
                )
            }),
        )
        .add(
            "/{workspace_id}/policy",
            aide::axum::routing::delete_with(delete_workspace_policy, |op| {
                super::mcp::document_tool(
                    op.id("DeleteWorkspacePolicy"),
                    "delete_workspace_policy",
                    "Remove a workspace's resource policy, leaving identity policies alone to decide. Succeeds when it has none.",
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
                    "Enable, suspend or resume entity versioning. Once enabled it cannot be disabled. While suspended, versions stored while enabled are kept: a write or deletion replaces only a state written while suspended.",
                )
            }),
        )
}

async fn observe_inbox(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(WorkspaceIdPath { workspace_id }): Path<WorkspaceIdPath>,
    Json(query): Json<workspace_workspaces::inbox::InboxQuery>,
) -> Result<Json<workspace_workspaces::inbox::Inbox>, ApiError> {
    Ok(Json(
        workspace_workspaces::inbox::observe(&ctx, actor, workspace_id, query).await?,
    ))
}
