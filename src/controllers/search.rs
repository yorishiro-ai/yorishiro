use axum::Json;
use axum::extract::{Query, State};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::extractors::{AuthContext, search_token_limiter};
use crate::controllers::openapi::Routes;
use crate::dtos::search::SearchEntitiesParams;
use crate::models::search::{self, SearchResponse};

pub(crate) async fn search_entities(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Query(params): Query<SearchEntitiesParams>,
) -> Result<Json<SearchResponse>, ApiError> {
    let mut query = search::SearchQuery::new(
        params.entity_type,
        crate::dtos::common::parse_filter_param(params.filter)?,
        params.limit,
    );
    query.omit_data = params.omit_data;
    query.mode = params.mode.unwrap_or_default();
    query.use_default_filter = params.default_filter.unwrap_or(true);

    let limiter = search_token_limiter(&ctx)?;
    let hits = search::search_for_actor(&ctx, &actor, &params.query_text, query, &limiter).await?;
    Ok(Json(hits))
}

pub fn routes() -> Routes {
    Routes::new().tag("community").prefix("api/search").add(
        "/",
        aide::axum::routing::get_with(search_entities, |op| {
            super::mcp::document_tool(op.id("SearchEntities"), "search_entities", "Search entities within one workspace. mode=semantic (default) ranks by embedding similarity; mode=keyword matches words in the data without embeddings; mode=auto falls back to keyword search while embeddings are unavailable and sets search.degraded. When the entity type default filter applies, search.default_filter_excluded_count says how many records it left out, so empty hits do not mean the records are absent. index.indexing indicates pending document embedding jobs; index.has_failed_embeddings indicates known unresolved document embedding failures.")
        }),
    )
}
