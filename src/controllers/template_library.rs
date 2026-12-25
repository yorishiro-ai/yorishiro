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
    let templates = template_templates::list_as(&ctx.db, &auth, page.into()).await?;
    Ok(Json(templates))
}

async fn get_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
) -> Result<Json<TemplateRecord>, ApiError> {
    let template = template_templates::get_as(&ctx.db, &auth, template_id).await?;
    Ok(Json(template))
}

async fn create_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Json(body): Json<CreateTemplateRequest>,
) -> Result<impl aide::axum::IntoApiResponse, ApiError> {
    let template = template_templates::create_as(&ctx.db, &auth, body.into()).await?;
    Ok(Created(template))
}

async fn update_template(
    State(ctx): State<AppContext>,
    AuthContext(auth): AuthContext,
    Path(TemplateIdPath { template_id }): Path<TemplateIdPath<Uuid>>,
    Json(body): Json<UpdateTemplateRequest>,
) -> Result<Json<TemplateRecord>, ApiError> {
    let template = template_templates::update_as(&ctx.db, &auth, template_id, body.into()).await?;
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
    let template = template_templates::fork_as(&ctx.db, &auth, template_id, body.title).await?;
    Ok(Created(template))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/template-library")
        .add(
            "/",
            aide::axum::routing::get_with(list_templates, |op| super::mcp::document_tool(op.id("ListTemplateLibraryItems"), "list_template_library_items", "List the template library: your templates and the community-visible ones, including the official templates.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_template, |op| {
                super::mcp::document_tool(op.id("CreateTemplateLibraryItem"), "create_template_library_item", "Create a template in the tenant library; no workspace schema is created. The definition name only has to contain a character other than whitespace, and the official templates name themselves in lowercase words joined by hyphens, such as general-notes; follow that form so templates sort and read alike. An official template takes the same name as its title, while a tenant title is free.")
            }),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::get_with(get_template, |op| super::mcp::document_tool(op.id("GetTemplateLibraryItem"), "get_template_library_item", "Get a template from the library by ID.")),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::patch_with(update_template, |op| {
                super::mcp::document_tool(op.id("UpdateTemplateLibraryItem"), "update_template_library_item", "Update a template you own; existing workspace schemas are unchanged.")
            }),
        )
        .add(
            "/{template_id}",
            aide::axum::routing::delete_with(delete_template, |op| {
                super::mcp::document_tool(op.id("DeleteTemplateLibraryItem"), "delete_template_library_item", "Delete a template you own; existing workspace schemas are kept.")
            }),
        )
        .add(
            "/{template_id}/fork",
            aide::axum::routing::post_with(fork_template, |op| super::mcp::document_tool(op.id("ForkTemplateLibraryItem"), "fork_template_library_item", "Fork a visible template into your library.")),
        )
}
