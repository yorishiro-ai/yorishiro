//! Following an origin template: `/api/schemas/upstream-changes`, `merge-preview` and `merge`.
//!
//! These routes share the `/api/schemas` prefix because merging is a schema operation from the client's side.

use crate::controllers::ApiError;
use crate::controllers::Created;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::middleware::access_log::noted;
use crate::controllers::openapi::Routes;
use crate::dtos::schemas::SchemaVersionPath;
use crate::edition::ee::models::schema_schemas::UpstreamChange;
use crate::models::iam::policy::Action;
use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;

use crate::edition::ee::dtos::origin::{MergeParams, MergeResponse};
use crate::edition::ee::models::schema_schemas as origin;
use crate::edition::ee::models::schema_schemas::MergePlan;

/// `GET /api/schemas/upstream-changes`: schemas whose origin template has moved on.
async fn list_upstream_changes(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(page): Query<crate::dtos::common::PageParams>,
) -> Result<Json<Vec<UpstreamChange>>, ApiError> {
    let changes = origin::list_for_actor(&ctx, &actor, page.into()).await?;
    Ok(Json(changes))
}

/// Previews following the origin template for an exact schema version.
async fn merge_preview(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
) -> Result<Json<MergePlan>, ApiError> {
    Ok(Json(
        origin::merge_preview_for_actor(&ctx, actor, schema_id, version).await?,
    ))
}

/// Writes the merged definition as the next version.
async fn merge_apply(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(SchemaVersionPath { schema_id, version }): Path<SchemaVersionPath>,
    Query(params): Query<MergeParams>,
) -> Result<Created<MergeResponse>, ApiError> {
    let merged =
        origin::merge_apply_for_actor(&ctx, actor, schema_id, version, params.strategy).await?;
    noted(
        Action::ApplySchemaMerge,
        &serde_json::json!({"schema_id": merged.schema.schema_body_id, "version": merged.schema.version}),
    );
    Ok(Created(merged))
}

pub fn routes() -> Routes {
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("api/schemas")
        .add(
            "/upstream-changes",
            aide::axum::routing::get_with(list_upstream_changes, |op| {
                document_tool(
                    op.id("ListSchemaUpstreamChanges"),
                    "list_schema_upstream_changes",
                    "List workspace schemas with pending updates from their origin templates. Narrow large sets with limit.",
                )
            }),
        )
        .add(
            "/{schema_id}/versions/{version}/merge-preview",
            aide::axum::routing::get_with(merge_preview, |op| {
                document_tool(
                    op.id("PreviewSchemaMerge"),
                    "preview_schema_merge",
                    "Preview merging the origin template's changes into the active schema version. Only for schemas created from a library template.",
                )
            }),
        )
        .add(
            "/{schema_id}/versions/{version}/merge",
            aide::axum::routing::post_with(merge_apply, |op| {
                document_tool(
                    op.id("ApplySchemaMerge"),
                    "apply_schema_merge",
                    "Merge the origin template's changes into a new version of the active schema. strategy=merge (default) refuses conflicts; strategy=accept_upstream discards local changes. Only for schemas created from a library template.",
                )
            }),
        )
}
