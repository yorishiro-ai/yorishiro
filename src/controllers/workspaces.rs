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
    let mut records = Vec::new();
    for record in workspace_workspaces::list_for_actor(&ctx.db, &actor).await? {
        records.push(record.present(&ctx).await);
    }
    Ok(Json(records))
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

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/workspaces")
        .add(
            "/",
            aide::axum::routing::get_with(list_workspaces, |op| op.id("ListWorkspaces").description("List the workspaces the caller can read.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_workspace, |op| op.id("CreateWorkspace").description("Create a workspace.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::get_with(get_workspace, |op| op.id("GetWorkspace").description("Get workspace details, counts, effective entity cap and the embedding in use")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::patch_with(update_workspace, |op| op.id("UpdateWorkspace").description("Update a workspace's resource tags, including its display name (Name). Changing the manual entity cap also needs permission to update the tenant.")),
        )
        .add(
            "/{workspace_id}",
            aide::axum::routing::delete_with(delete_workspace, |op| op.id("DeleteWorkspace").description("Permanently delete a workspace and its data. The tenant's last workspace cannot be deleted.")),
        )
        .add(
            "/{workspace_id}/versioning",
            aide::axum::routing::get_with(get_workspace_versioning, |op| {
                op.id("GetWorkspaceVersioning").description("Get a workspace's entity versioning state.")
            }),
        )
        .add(
            "/{workspace_id}/versioning",
            aide::axum::routing::put_with(put_workspace_versioning, |op| {
                op.id("PutWorkspaceVersioning").description("Enable, suspend or resume entity versioning for a workspace. Enabling is one-way; `suspended` keeps history and overwrites the live state.")
            }),
        )
}
