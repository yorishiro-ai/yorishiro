//! REST routes for the workspace schema.

use crate::controllers::Created;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use serde_json::Value;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::openapi::Routes;
use crate::dtos::schemas::{
    CreateSchemaRequest, CreateSchemaResponse, DeleteSchemaParams, SchemaVersionPath,
    UpdateSchemaRequest,
};
use crate::models::schema_schemas::{self, SchemaBodyRecord, SchemaRecord, SchemaSummary};

pub(crate) const CREATE_SCHEMA_DESCRIPTION: &str = "Create the workspace's schema or activate its next version, archiving the previous active one. Supply exactly one of a definition or a template_id from list_template_library_items. Fork an unlisted marketplace template first.";

pub(crate) async fn delete_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<Uuid>,
    >,
    Query(params): Query<DeleteSchemaParams>,
) -> Result<axum::response::NoContent, ApiError> {
    schema_schemas::delete_for_actor(
        &ctx,
        actor,
        schema_id,
        None,
        params.all_versions.unwrap_or(false),
    )
    .await?;
    Ok(axum::response::NoContent)
}

async fn delete_schema_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<axum::response::NoContent, ApiError> {
    schema_schemas::delete_for_actor(&ctx, actor, schema_id, Some(version), false).await?;
    Ok(axum::response::NoContent)
}

async fn archive_schema_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<Json<SchemaRecord>, ApiError> {
    Ok(Json(
        schema_schemas::archive_for_actor(&ctx, actor, schema_id, version).await?,
    ))
}

pub(crate) async fn list_schemas(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<SchemaSummary>>, ApiError> {
    let summaries = schema_schemas::list_for_actor(&ctx, &actor, page.into()).await?;
    Ok(Json(summaries))
}

async fn create_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<CreateSchemaRequest>,
) -> Result<Created<CreateSchemaResponse>, ApiError> {
    Ok(Created(
        schema_schemas::create_for_actor(&ctx, actor, body.try_into()?).await?,
    ))
}

async fn get_active_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<SchemaRecord>, ApiError> {
    Ok(Json(
        schema_schemas::get_active_for_actor(&ctx, actor).await?,
    ))
}

async fn get_schema_body(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<Uuid>,
    >,
) -> Result<Json<SchemaBodyRecord>, ApiError> {
    Ok(Json(
        schema_schemas::get_body_for_actor(&ctx, actor, schema_id).await?,
    ))
}

async fn update_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<Uuid>,
    >,
    Json(body): Json<UpdateSchemaRequest>,
) -> Result<Json<SchemaBodyRecord>, ApiError> {
    Ok(Json(
        schema_schemas::update_body_for_actor(&ctx, actor, schema_id, body.resource_tags).await?,
    ))
}

async fn get_schema_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<Json<SchemaRecord>, ApiError> {
    Ok(Json(
        schema_schemas::get_version_for_actor(&ctx, actor, schema_id, version).await?,
    ))
}

async fn list_schema_versions(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<Uuid>,
    >,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<SchemaSummary>>, ApiError> {
    Ok(Json(
        schema_schemas::list_versions_for_actor(&ctx, actor, schema_id, page.into()).await?,
    ))
}

pub(crate) async fn get_entity_type_json_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityTypePath { entity_type }): Path<
        crate::dtos::common::EntityTypePath<String>,
    >,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        schema_schemas::entity_type_json_schema_for_actor(&ctx, actor, &entity_type).await?,
    ))
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/schemas")
        .add(
            "/",
            aide::axum::routing::get_with(list_schemas, |op| super::mcp::document_tool(op.id("ListSchemas"), "list_schemas", "List schema summaries, including archived versions. Narrow large sets with limit.")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_schema, |op| super::mcp::document_tool(op.id("CreateSchema"), "create_schema", CREATE_SCHEMA_DESCRIPTION)),
        )
        .add(
            "/active",
            aide::axum::routing::get_with(get_active_schema, |op| super::mcp::document_tool(op.id("GetActiveSchema"), "get_active_schema", "Get the workspace's active schema.")),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::get_with(get_schema_body, |op| super::mcp::document_tool(op.id("GetSchema"), "get_schema", "Get a schema body by UUID, without its definition.")),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::patch_with(update_schema, |op| super::mcp::document_tool(op.id("UpdateSchema"), "update_schema", "Update the resource tags of a schema body.")),
        )
        .add(
            "/{schema_id}/versions",
            aide::axum::routing::get_with(list_schema_versions, |op| super::mcp::document_tool(op.id("ListSchemaVersions"), "list_schema_versions", "List versions of a schema by body UUID, including archived versions. Narrow large sets with limit.")),
        )
        .add(
            "/{schema_id}/versions/{version}",
            aide::axum::routing::get_with(get_schema_version, |op| super::mcp::document_tool(op.id("GetSchemaVersion"), "get_schema_version", "Get one schema version by body UUID and version number.")),
        )
        .add(
            "/{schema_id}/versions/{version}",
            aide::axum::routing::delete_with(delete_schema_version, |op| {
                super::mcp::document_tool(
                    op.id("DeleteSchemaVersion"),
                    "delete_schema_version",
                    "Delete one archived version of a schema. Refused while entities, entity versions, undo snapshots or forks reference it, or when it separates two different x-omitted-means declarations of a field.",
                )
            }),
        )
        .add(
            "/{schema_id}/versions/{version}/archive",
            aide::axum::routing::post_with(archive_schema_version, |op| {
                super::mcp::document_tool(
                    op.id("ArchiveSchema"),
                    "archive_schema",
                    "Archive a schema version. Entities, history and fork references are kept, and no older version is reactivated. Archiving the active version stops entity creation until a schema is active again. A version then created from an inline definition no longer follows the origin template.",
                )
            }),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::delete_with(delete_schema, |op| super::mcp::document_tool(op.id("DeleteSchema"), "delete_schema", "Permanently delete a schema body and all its versions. A body with several versions needs all_versions=true; use delete_schema_version for one archived version. Refused while entities, entity versions, undo snapshots or forks reference it.")),
        )
        .add(
            "/active/entity-types/{entity_type}/json-schema",
            aide::axum::routing::get_with(get_entity_type_json_schema, |op| {
                super::mcp::document_tool(
                    op.id("GetEntityTypeJsonSchema"),
                    "get_entity_type_json_schema",
                    "Get the JSON Schema of an entity type in the active schema.",
                )
            }),
        )
}
