//! One query over several workspaces and entity types.

use loco_rs::app::AppContext;
use serde::Serialize;
use uuid::Uuid;

use super::{
    ObservationScope, SearchHit, SearchIndex, SearchInfo, SearchMode, SearchObservation,
    SearchQuery, SearchResponse, run_workspace,
};
use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::models::iam::{
    access::{only_workspace, read_workspaces},
    policy::Action,
};

const MAX_WORKSPACES: usize = 10;
const MAX_ENTITY_TYPES: usize = 10;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct AcrossResponse {
    hits: Vec<SearchHit>,
    scopes: Vec<AcrossScope>,
    /// True when every searched scope ranked by meaning with the same model, endpoint and query vector.
    /// Only then are `hits` ordered by distance; otherwise they stay grouped in the order of `scopes`.
    distances_comparable: bool,
}

/// How one workspace and entity type was searched, or why it was not.
#[derive(Serialize, schemars::JsonSchema)]
struct AcrossScope {
    workspace_id: Uuid,
    entity_type: Option<String>,
    search: Option<SearchInfo>,
    index: Option<SearchIndex>,
    observation: Option<SearchObservation>,
    error: Option<ScopeError>,
}

#[derive(Clone, Serialize, schemars::JsonSchema)]
struct ScopeError {
    code: &'static str,
    message: String,
}

impl AcrossScope {
    fn failed(workspace_id: Uuid, entity_type: Option<String>, error: &YorishiroError) -> Self {
        Self {
            workspace_id,
            entity_type,
            search: None,
            index: None,
            observation: None,
            error: Some(ScopeError {
                code: error.trail_code(),
                message: error.trail_message(),
            }),
        }
    }
}

/// Removes repeats, keeping the first occurrence, and bounds how many remain.
fn distinct<T: PartialEq>(
    values: Vec<T>,
    most: usize,
    field: &str,
) -> Result<Vec<T>, YorishiroError> {
    let mut kept: Vec<T> = Vec::new();
    for value in values {
        if !kept.contains(&value) {
            kept.push(value);
        }
        if kept.len() > most {
            break;
        }
    }
    if kept.is_empty() || kept.len() > most {
        return Err(YorishiroError::invalid_input(
            format!("{field} must hold 1 to {most} values"),
            "omit the field or split the search",
        ));
    }
    Ok(kept)
}

/// What ranked one workspace's hits.
type Embedding = (
    String,
    crate::services::embedding::VectorSource,
    std::sync::Arc<[f32]>,
);

/// Query vectors this close came from the same input to the same model, so a different query instruction shows here.
fn same_space(a: &Embedding, b: &Embedding) -> bool {
    a.0 == b.0
        && a.1 == b.1
        && a.2.len() == b.2.len()
        && a.2
            .iter()
            .zip(b.2.iter())
            .all(|(x, y)| (x - y).abs() < 1e-3)
}

struct WorkspaceResult {
    scopes: Vec<AcrossScope>,
    hits: Vec<SearchHit>,
    /// Absent when nothing in the workspace was ranked by meaning.
    embedding: Option<Embedding>,
    /// Whether the workspace was searched by keyword, which has no distance.
    unranked: bool,
}

pub(crate) async fn search_across(
    ctx: &AppContext,
    actor: &AuthContext,
    text: &str,
    query: SearchQuery,
    workspace_ids: Option<Vec<Uuid>>,
    entity_types: Option<Vec<String>>,
    limiter: &crate::controllers::middleware::rate_limit::RateLimiter,
) -> Result<AcrossResponse, YorishiroError> {
    let types = match entity_types {
        Some(types) => distinct(types, MAX_ENTITY_TYPES, "entity_types")?
            .into_iter()
            .map(Some)
            .collect(),
        None => vec![None],
    };
    let permitted = read_workspaces(&ctx.db, actor, Action::SearchEntities).await?;
    let workspaces = match workspace_ids {
        Some(ids) => distinct(ids, MAX_WORKSPACES, "workspace_ids")?,
        None => vec![only_workspace(permitted.clone())?],
    };
    let queries: Vec<SearchQuery> = types
        .into_iter()
        .map(|entity_type| SearchQuery {
            entity_type,
            ..query.clone()
        })
        .collect();

    let results = futures::future::join_all(workspaces.into_iter().map(|workspace_id| {
        search_one(
            ctx,
            actor,
            workspace_id,
            permitted.contains(&workspace_id),
            text,
            &queries,
            limiter,
        )
    }))
    .await;

    let mut response = AcrossResponse {
        hits: Vec::new(),
        scopes: Vec::new(),
        distances_comparable: true,
    };
    let mut first = None;
    for result in results {
        let result = result?;
        if result.unranked {
            response.distances_comparable = false;
        }
        if let Some(embedding) = result.embedding
            && !same_space(first.get_or_insert_with(|| embedding.clone()), &embedding)
        {
            response.distances_comparable = false;
        }
        response.scopes.extend(result.scopes);
        response.hits.extend(result.hits);
    }
    // Nothing was compared when every scope failed.
    response.distances_comparable &= response.scopes.iter().any(|scope| scope.error.is_none());
    if response.distances_comparable {
        response.hits.sort_by(|a, b| {
            a.distance
                .unwrap_or(f64::INFINITY)
                .total_cmp(&b.distance.unwrap_or(f64::INFINITY))
                .then_with(|| a.entity.id.cmp(&b.entity.id))
        });
    }
    Ok(response)
}

/// A workspace that cannot be searched is reported in its scopes; only a server fault fails the call.
async fn search_one(
    ctx: &AppContext,
    actor: &AuthContext,
    workspace_id: Uuid,
    permitted: bool,
    text: &str,
    queries: &[SearchQuery],
    limiter: &crate::controllers::middleware::rate_limit::RateLimiter,
) -> Result<WorkspaceResult, YorishiroError> {
    let outcome = if permitted {
        let mut selected = actor.clone();
        selected.workspace_id = Some(workspace_id);
        run_workspace(ctx, &selected, workspace_id, text, queries, limiter).await
    } else {
        crate::controllers::middleware::access_log::noted(
            Action::SearchEntities,
            &serde_json::json!({"workspace_id": workspace_id, "error": "access_denied"}),
        );
        Err(YorishiroError::WorkspaceAccessDenied)
    };
    let mut result = WorkspaceResult {
        scopes: Vec::with_capacity(queries.len()),
        hits: Vec::new(),
        embedding: None,
        unranked: false,
    };
    let (found, mode, reason) = match outcome {
        Ok(outcome) => outcome,
        Err(error @ YorishiroError::Internal(_)) => return Err(error),
        Err(error) => {
            result.scopes = queries
                .iter()
                .map(|query| AcrossScope::failed(workspace_id, query.entity_type.clone(), &error))
                .collect();
            return Ok(result);
        }
    };
    result.unranked = mode == SearchMode::Keyword;
    let health = match reason {
        Some(_) => super::health::observe_for_fallback(ctx, workspace_id).await,
        None => None,
    };
    for (query, mut found) in queries.iter().zip(found) {
        result.embedding = result.embedding.or_else(|| found.embedding.take());
        let scope = ObservationScope {
            workspace_id,
            query_text: text.to_owned(),
            entity_type: query.entity_type.clone(),
            filter: query.filter.clone(),
            use_default_filter: query.use_default_filter,
            default_filter: None,
            requested_mode: query.mode,
            effective_mode: None,
            limit: std::cmp::max(query.limit, 1),
        };
        let mut response = SearchResponse::new(found, scope, mode, reason, None);
        response.search.embedding_health.clone_from(&health);
        result.hits.append(&mut response.hits);
        result.scopes.push(AcrossScope {
            workspace_id,
            entity_type: query.entity_type.clone(),
            search: Some(response.search),
            index: Some(response.index),
            observation: Some(response.observation),
            error: None,
        });
    }
    Ok(result)
}
