use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::{AuthContext, search_token_limiter};
use crate::controllers::openapi::Routes;
use crate::dtos::search::{SearchAcrossRequest, SearchEntitiesParams};
use crate::models::search::{self, SearchFailure, SearchResponse};

pub(crate) async fn search_entities(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<SearchEntitiesParams>,
) -> Result<Json<SearchResponse>, SearchFailure> {
    let mut query = search::SearchQuery::new(
        params.entity_type,
        crate::dtos::common::parse_filter_param(params.filter)?,
        params.limit,
    );
    query.omit_data = params.omit_data;
    query.mode = params.mode.unwrap_or_default();
    query.use_default_filter = params.default_filter.unwrap_or(true);

    let limiter = search_token_limiter(&ctx).map_err(|error| error.0)?;
    let hits = search::search_for_actor(
        &ctx,
        &actor,
        &params.query_text,
        query,
        params.control_entity_id,
        &limiter,
    )
    .await?;
    Ok(Json(hits))
}

async fn search_entities_across(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<SearchAcrossRequest>,
) -> Result<Json<search::AcrossResponse>, ApiError> {
    let mut query =
        search::SearchQuery::new(None, body.filter.map(serde_json::Value::Object), body.limit);
    query.omit_data = body.omit_data;
    query.mode = body.mode.unwrap_or_default();
    query.use_default_filter = body.default_filter.unwrap_or(true);

    let limiter = search_token_limiter(&ctx).map_err(|error| error.0)?;
    Ok(Json(
        search::search_across(
            &ctx,
            &actor,
            &body.query_text,
            query,
            body.workspace_ids,
            body.entity_types,
            &limiter,
        )
        .await?,
    ))
}

async fn get_embedding_health(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<search::EmbeddingHealth>, ApiError> {
    Ok(Json(search::health_for_actor(&ctx, &actor).await?))
}

impl IntoResponse for SearchFailure {
    fn into_response(self) -> Response {
        ApiError(self.error).with_body(|body| {
            if let Some(observation) = self.observation {
                body["observation"] = serde_json::json!(observation);
            }
        })
    }
}

impl aide::OperationOutput for SearchFailure {
    type Inner = ();

    fn inferred_responses(
        ctx: &mut aide::generate::GenContext,
        op: &mut aide::openapi::Operation,
    ) -> Vec<(Option<aide::openapi::StatusCode>, aide::openapi::Response)> {
        ApiError::inferred_responses(ctx, op)
    }
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("api/search")
        .add(
            "/across",
            aide::axum::routing::post_with(search_entities_across, |op| {
                super::mcp::document_tool(op.id("SearchEntitiesAcross"), "search_entities_across", "Search several workspaces and entity types in one call. A workspace that cannot be searched is reported in scopes.")
            }),
        )
        .add(
            "/health",
            aide::axum::routing::get_with(get_embedding_health, |op| {
                super::mcp::document_tool(op.id("GetEmbeddingHealth"), "get_embedding_health", "Report one workspace's embedding latency and failures over the last hour, and its current backlog. state=unknown means nothing was observed, not healthy.")
            }),
        )
        .add(
        "/",
        aide::axum::routing::get_with(search_entities, |op| {
            super::mcp::document_tool(op.id("SearchEntities"), "search_entities", "Search entities in one workspace. With entity_type and no filter, that type's default filter may hide records. Empty hits do not prove absence.")
        }),
    )
}
