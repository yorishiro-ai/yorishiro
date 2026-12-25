//! How records are kept: reference only, folded or restored, with the reasons.

use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::openapi::Routes;
use crate::dtos::common::EntityIdPath;
use crate::dtos::entity_retention::{CandidateParams, RecordRetentionRequest};
use crate::models::entity_retention_events::{self, Retention, RetentionCandidate};

async fn record_entity_retention(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityIdPath { entity_id }): Path<EntityIdPath<Uuid>>,
    Json(body): Json<RecordRetentionRequest>,
) -> Result<Json<Retention>, ApiError> {
    Ok(Json(
        entity_retention_events::record_for_actor(
            &ctx,
            &actor,
            entity_id,
            body.event,
            body.reason,
            body.revisit_when,
        )
        .await?,
    ))
}

async fn get_entity_retention(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(EntityIdPath { entity_id }): Path<EntityIdPath<Uuid>>,
) -> Result<Json<Retention>, ApiError> {
    Ok(Json(
        entity_retention_events::get_for_actor(&ctx, &actor, entity_id).await?,
    ))
}

async fn list_retention_candidates(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<CandidateParams>,
) -> Result<Json<Vec<RetentionCandidate>>, ApiError> {
    Ok(Json(
        entity_retention_events::candidates_for_actor(&ctx, &actor, params.into()).await?,
    ))
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .add(
            "/api/entities/{entity_id}/retention",
            aide::axum::routing::post_with(record_entity_retention, |op| {
                document_tool(
                    op.id("RecordEntityRetention"),
                    "record_entity_retention",
                    "Record a decision about how a record is kept, with its reason: reviewed, demoted (reference only, optionally with revisit_when), folded (after demoted), restored, needed (it was missed while demoted or folded) or dismissed (set a restore candidacy aside). The record itself is neither changed, hidden nor deleted.",
                )
            }),
        )
        .add(
            "/api/entities/{entity_id}/retention",
            aide::axum::routing::get_with(get_entity_retention, |op| {
                document_tool(
                    op.id("GetEntityRetention"),
                    "get_entity_retention",
                    "Read how one record is kept: active, reference or folded, when it was last reviewed, when it last changed a decision, and the history with reasons.",
                )
            }),
        )
        .add(
            "/api/retention-candidates",
            aide::axum::routing::get_with(list_retention_candidates, |op| {
                document_tool(
                    op.id("ListRetentionCandidates"),
                    "list_retention_candidates",
                    "List records to consider demoting (kind=demote: declared about over quiet_days with no changed decision) or restoring (kind=restore: missed, come up again or depending on changed records), each with its reasons. For demotion, records with no declarations are not candidates. Nothing is demoted or restored automatically.",
                )
            }),
        )
}
