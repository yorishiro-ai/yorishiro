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
    let query = search::SearchQuery::new(
        params.entity_type,
        crate::dtos::common::parse_filter_param(params.filter)?,
        params.limit,
    );

    let limiter = search_token_limiter(&ctx)?;
    let hits = search::search_for_actor(&ctx, &actor, &params.query_text, query, &limiter).await?;
    Ok(Json(hits))
}

pub fn routes() -> Routes {
    Routes::new().tag("community").prefix("api/search").add(
        "/",
        aide::axum::routing::get_with(search_entities, |op| op.id("SearchEntities")),
    )
}
