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
    CreateSchemaRequest, CreateSchemaResponse, SchemaVersionPath, UpdateSchemaRequest,
};
use crate::models::schema_schemas::{self, SchemaBodyRecord, SchemaRecord, SchemaSummary};

pub(crate) async fn archive_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<String>,
    >,
) -> Result<Json<SchemaRecord>, ApiError> {
    let schema_id = super::action_resource_id(&schema_id, ":archive")?;
    Ok(Json(
        schema_schemas::archive_for_actor(&ctx, actor, schema_id, None).await?,
    ))
}

pub(crate) async fn delete_schema(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::SchemaIdPath { schema_id }): Path<
        crate::dtos::common::SchemaIdPath<Uuid>,
    >,
) -> Result<axum::response::NoContent, ApiError> {
    schema_schemas::delete_for_actor(&ctx, actor, schema_id, None).await?;
    Ok(axum::response::NoContent)
}

async fn delete_schema_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<axum::response::NoContent, ApiError> {
    schema_schemas::delete_for_actor(&ctx, actor, schema_id, Some(version)).await?;
    Ok(axum::response::NoContent)
}

async fn archive_schema_version(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<Json<SchemaRecord>, ApiError> {
    Ok(Json(
        schema_schemas::archive_for_actor(&ctx, actor, schema_id, Some(version)).await?,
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
            aide::axum::routing::get_with(list_schemas, |op| op.id("ListSchemas")),
        )
        .add(
            "/",
            aide::axum::routing::post_with(create_schema, |op| op.id("CreateSchema")),
        )
        .add(
            "/active",
            aide::axum::routing::get_with(get_active_schema, |op| op.id("GetActiveSchema")),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::get_with(get_schema_body, |op| op.id("GetSchema")),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::patch_with(update_schema, |op| op.id("UpdateSchema")),
        )
        .add(
            "/{schema_id}/versions",
            aide::axum::routing::get_with(list_schema_versions, |op| op.id("ListSchemaVersions")),
        )
        .add(
            "/{schema_id}/versions/{version}",
            aide::axum::routing::get_with(get_schema_version, |op| op.id("GetSchemaVersion")),
        )
        .add(
            "/{schema_id}/versions/{version}",
            aide::axum::routing::delete_with(delete_schema_version, |op| {
                op.id("DeleteSchemaVersion")
            }),
        )
        .add(
            "/{schema_id}/versions/{version}/archive",
            aide::axum::routing::post_with(archive_schema_version, |op| {
                op.id("ArchiveSchemaVersion")
            }),
        )
        .add(
            "/{schema_id}",
            aide::axum::routing::delete_with(delete_schema, |op| op.id("DeleteSchema")),
        )
        .add_action(
            "/{schema_id}",
            ":archive",
            aide::axum::routing::post_with(archive_schema, |op| op.id("ArchiveSchema")),
        )
        .add(
            "/active/entity-types/{entity_type}/json-schema",
            aide::axum::routing::get_with(get_entity_type_json_schema, |op| {
                op.id("GetEntityTypeJsonSchema")
            }),
        )
}
