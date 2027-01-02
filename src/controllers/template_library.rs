//! REST routes for the workspace template library.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::common::TemplateIdPath;
use crate::dtos::template_library::{
    CreateTemplateRequest, ForkTemplateRequest, UpdateTemplateRequest,
};
use crate::models::template_templates::{self, TemplateRecord};

async fn list_templates(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<TemplateRecord>>, ApiError> {
    let templates = template_templates::list_as(&ctx, &auth, page.into()).await?;
    Ok(Json(templates))
}

async fn get_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
) -> Result<Json<TemplateRecord>, ApiError> {
    let template = template_templates::get_as(&ctx, &auth, template_id).await?;
    Ok(Json(template))
}

async fn create_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Json(body): Json<CreateTemplateRequest>,
) -> Result<impl aide::axum::IntoApiResponse, ApiError> {
    let template = template_templates::create_as(&ctx.db, &auth, body).await?;
    Ok(Created(template))
}

async fn update_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<UpdateTemplateRequest>,
) -> Result<Json<TemplateRecord>, ApiError> {
    let template = template_templates::update_as(&ctx, &auth, template_id, body.into()).await?;
    Ok(Json(template))
}

pub(crate) async fn delete_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
) -> Result<axum::response::NoContent, ApiError> {
    template_templates::delete_as(&ctx.db, &auth, template_id).await?;
    Ok(axum::response::NoContent)
}

async fn fork_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<ForkTemplateRequest>,
) -> Result<impl aide::axum::IntoApiResponse, ApiError> {
    let template = template_templates::fork_as(&ctx, &auth, template_id, body.title).await?;
    Ok(Created(template))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/template-library")
        .add(
            "/",
            aide::axum::routing::get_with(list_templates, |op| super::mcp::document_tool(op.id("ListTemplateLibraryItems"), "list_template_library_items", "List the template library: your templates, the official templates and, where the deployment shares them, other tenants' community templates. Narrow large sets with limit.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_template, |op| {
                super::mcp::document_tool(op.id("CreateTemplateLibraryItem"), "create_template_library_item", "Create a template in your library without creating a workspace schema. definition has the same shape as in create_schema.")
            }),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::get_with(get_template, |op| super::mcp::document_tool(op.id("GetTemplateLibraryItem"), "get_template_library_item", "Get a template from the library by ID.")),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::patch_with(update_template, |op| {
                super::mcp::document_tool(op.id("UpdateTemplateLibraryItem"), "update_template_library_item", "Update a template you own. A supplied definition replaces the whole definition. Existing workspace schemas are unchanged.")
            }),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::delete_with(delete_template, |op| {
                super::mcp::document_tool(op.id("DeleteTemplateLibraryItem"), "delete_template_library_item", "Permanently delete a template you own, including its marketplace versions and reviews. Workspace schemas created from it are kept but can no longer merge its updates.")
            }),
        )
        .add(
            "/{template_id}/fork",
            aide::axum::routing::post_with(fork_template, |op| super::mcp::document_tool(op.id("ForkTemplateLibraryItem"), "fork_template_library_item", "Fork a visible template into your library.")),
        )
}
