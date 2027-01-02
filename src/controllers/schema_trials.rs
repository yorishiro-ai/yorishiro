//! Types and choices on trial, before the schema adopts them.

use axum::Json;
use axum::extract::{Path, Query, State};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::openapi::Routes;
use crate::dtos::schema_trials::{
    DecideTrialRequest, RecordTrialRequest, TrialIdPath, TrialListParams,
};
use crate::models::schema_trials::{self, TrialSummary};

async fn record_schema_trial(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<RecordTrialRequest>,
) -> Result<Json<TrialSummary>, ApiError> {
    Ok(Json(
        schema_trials::record_for_actor(&ctx, &actor, body).await?,
    ))
}

async fn list_schema_trials(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<TrialListParams>,
) -> Result<Json<Vec<TrialSummary>>, ApiError> {
    Ok(Json(
        schema_trials::list_for_actor(&ctx, &actor, params.into()).await?,
    ))
}

async fn decide_schema_trial(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Path(TrialIdPath { trial_id }): Path<TrialIdPath>,
    Json(body): Json<DecideTrialRequest>,
) -> Result<Json<TrialSummary>, ApiError> {
    Ok(Json(
        schema_trials::decide_for_actor(&ctx, &actor, trial_id, body.status, body.reason).await?,
    ))
}

pub(crate) fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .add(
            "/api/schema-trials",
            aide::axum::routing::post_with(record_schema_trial, |op| {
                document_tool(
                    op.id("RecordSchemaTrial"),
                    "record_schema_trial",
                    "Record a type, field or choice to try when the existing ones do not fit. The schema and records stay unchanged.",
                )
            }),
        )
        .add(
            "/api/schema-trials",
            aide::axum::routing::get_with(list_schema_trials, |op| {
                document_tool(
                    op.id("ListSchemaTrials"),
                    "list_schema_trials",
                    "List schema trials. Narrow large sets with limit.",
                )
            }),
        )
        .add(
            "/api/schema-trials/{trial_id}/decision",
            aide::axum::routing::post_with(decide_schema_trial, |op| {
                document_tool(
                    op.id("DecideSchemaTrial"),
                    "decide_schema_trial",
                    "Record the decision on a trial with its reason. To adopt it, send the full new definition to create_schema.",
                )
            }),
        )
}
