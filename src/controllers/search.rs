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
                super::mcp::document_tool(op.id("SearchEntitiesAcross"), "search_entities_across", "Search several workspaces and entity types in one call. The query is embedded once per workspace. hits merges the results, each naming its workspace_id and entity_type, ordered by distance only when distances_comparable is true. scopes reports every workspace and type separately, with an error where it could not be searched, so check it before treating an absence as real.")
            }),
        )
        .add(
            "/health",
            aide::axum::routing::get_with(get_embedding_health, |op| {
                super::mcp::document_tool(op.id("GetEmbeddingHealth"), "get_embedding_health", "Report what the server observed of embedding in one workspace over the last hour: query latency and failures, queries no worker has started, pending and failed document embeddings. Use it when search is slow or unavailable. state is unknown when nothing was observed, which does not mean healthy.")
            }),
        )
        .add(
        "/",
        aide::axum::routing::get_with(search_entities, |op| {
            super::mcp::document_tool(op.id("SearchEntities"), "search_entities", "Search entities within one workspace. mode=semantic (default) ranks by embedding similarity; mode=keyword matches words in the data without embeddings; mode=auto falls back to keyword search while embeddings are unavailable and sets search.degraded. Pass control_entity_id to check whether a known entity appears in the same results. observation records the search scope and what remains unverified; empty hits do not prove absence. Backend errors can carry an unavailable observation. When the entity type default filter applies, search.default_filter_excluded_count says how many records it left out. index.indexing indicates pending document embedding jobs; index.has_failed_embeddings indicates known unresolved document embedding failures.")
        }),
    )
}
