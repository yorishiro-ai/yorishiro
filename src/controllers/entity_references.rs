//! Declared evidence about how records were consulted and used.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::openapi::Routes;
use crate::dtos::entity_references::{
    RecordReferencesRequest, RecordSceneArrivalRequest, SceneArrivalQuery, SummaryQuery,
};
use crate::models::entity_reference_counts::{self, ReferenceSummary};
use crate::models::scene_arrivals::{self, Arrival, SceneSummary};

async fn record_references(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<RecordReferencesRequest>,
) -> Result<StatusCode, ApiError> {
    entity_reference_counts::record_for_actor(&ctx, &actor, body.references, body.arrival_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn get_entity_reference_summary(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(crate::dtos::common::EntityIdPath { entity_id }): Path<
        crate::dtos::common::EntityIdPath<Uuid>,
    >,
) -> Result<Json<ReferenceSummary>, ApiError> {
    Ok(Json(
        entity_reference_counts::summary_for_actor(&ctx, &actor, entity_id).await?,
    ))
}

async fn list_entity_reference_summaries(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(query): Query<SummaryQuery>,
) -> Result<Json<Vec<ReferenceSummary>>, ApiError> {
    Ok(Json(
        entity_reference_counts::summaries_for_actor(&ctx, &actor, query.try_into()?).await?,
    ))
}

async fn record_scene_arrival(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<RecordSceneArrivalRequest>,
) -> Result<Json<Arrival>, ApiError> {
    Ok(Json(
        scene_arrivals::record_for_actor(&ctx, &actor, body.scene, body.materials, body.shadow)
            .await?,
    ))
}

async fn get_scene_arrival_summary(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(query): Query<SceneArrivalQuery>,
) -> Result<Json<SceneSummary>, ApiError> {
    Ok(Json(
        scene_arrivals::summary_for_actor(&ctx, &actor, query.scene).await?,
    ))
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .add(
            "/api/entity-references",
            aide::axum::routing::post_with(record_references, |op| {
                document_tool(
                    op.id("RecordEntityReference"),
                    "record_entity_reference",
                    "Declare how records were used, in up to 100 declarations with a one-word scene each. With arrival_id, use that arrival's scene; it can be closed only once.",
                )
            }),
        )
        .add(
            "/api/entity-references",
            aide::axum::routing::get_with(list_entity_reference_summaries, |op| {
                document_tool(
                    op.id("ListEntityReferenceSummaries"),
                    "list_entity_reference_summaries",
                    "Read declared reference counts for the records in comma-separated entity_ids, or else the workspace's records, newest first. Narrow large sets with limit. A record with no declaration is unrecorded, not unused.",
                )
            }),
        )
        .add(
            "/api/entities/{entity_id}/references",
            aide::axum::routing::get_with(get_entity_reference_summary, |op| {
                document_tool(
                    op.id("GetEntityReferenceSummary"),
                    "get_entity_reference_summary",
                    "Read the declared reference counts for one record.",
                )
            }),
        )
        .add(
            "/api/scene-arrivals",
            aide::axum::routing::post_with(record_scene_arrival, |op| {
                document_tool(
                    op.id("RecordSceneArrival"),
                    "record_scene_arrival",
                    "Record that a scene was reached, before its outcome. Close it with record_entity_reference and the returned arrival_id. shadow keeps outcomes out of use counts.",
                )
            }),
        )
        .add(
            "/api/scene-arrivals/summary",
            aide::axum::routing::get_with(get_scene_arrival_summary, |op| {
                document_tool(
                    op.id("GetSceneArrivalSummary"),
                    "get_scene_arrival_summary",
                    "Read arrival counts per scene. A scene that is absent is unmeasured, not zero.",
                )
            }),
        )
}
