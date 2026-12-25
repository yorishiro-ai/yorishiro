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
        schema_trials::record_for_actor(&ctx, &actor, body.into()).await?,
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
                    "Note that the existing types or choices did not fit: name the type, field or choice to try, with a one-word scene and the reason. It creates the trial on its first sighting and adds to it afterwards, without changing the schema or any record.",
                )
            }),
        )
        .add(
            "/api/schema-trials",
            aide::axum::routing::get_with(list_schema_trials, |op| {
                document_tool(
                    op.id("ListSchemaTrials"),
                    "list_schema_trials",
                    "List types and choices on trial with their reasons and scenes. recurred=true keeps those seen in two or more scenes, the candidates to adopt. Trials are kept apart from records and entity lists.",
                )
            }),
        )
        .add(
            "/api/schema-trials/{trial_id}/decision",
            aide::axum::routing::post_with(decide_schema_trial, |op| {
                document_tool(
                    op.id("DecideSchemaTrial"),
                    "decide_schema_trial",
                    "Record the decision on a trial: adopted, shelved, or trial to watch it again, with the reason. It records the decision only; add an adopted type or choice with update_schema.",
                )
            }),
        )
}
