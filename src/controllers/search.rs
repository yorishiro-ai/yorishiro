use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::{AuthContext, search_token_limiter};
use crate::controllers::openapi::Routes;
use crate::dtos::search::SearchEntitiesParams;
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
    Routes::new().tag("community").prefix("api/search").add(
        "/",
        aide::axum::routing::get_with(search_entities, |op| {
            super::mcp::document_tool(op.id("SearchEntities"), "search_entities", "Search entities within one workspace. mode=semantic (default) ranks by embedding similarity; mode=keyword matches words in the data without embeddings; mode=auto falls back to keyword search while embeddings are unavailable and sets search.degraded. Pass control_entity_id to check whether a known entity appears in the same results. observation records the search scope and what remains unverified; empty hits do not prove absence. Backend errors can carry an unavailable observation. When the entity type default filter applies, search.default_filter_excluded_count says how many records it left out. index.indexing indicates pending document embedding jobs; index.has_failed_embeddings indicates known unresolved document embedding failures.")
        }),
    )
}
