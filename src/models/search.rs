//! Vector similarity search over `entity_entities`.
//!
//! Embeddings live in the separate `entity_embeddings` table, so vector queries join `entity_entities e` to it.
//!
//! `search_by_vector` validates the query and then hands it to one backend module.
//! `postgres` selects candidates from the workspace HNSW index.
//! `sqlite` selects candidates by exact sqlite-vec distance.
//! Both use the same final ranking and filtering, though approximate candidate selection can omit matches.
//!
//! Every promoted workspace has one partial HNSW index on its `entity_embeddings` partition.
//! The index expression follows the dimension bands described in `entity_embeddings::indexes`.
//! The index selects candidates, and the final rank always uses the original full-precision coordinates.
//!
//! Embedding generation follows two paths.
//! Document embedding is asynchronous: the embedding sync worker (`workers::embedding_sync`) generates and stores vectors after entity writes.
//! Query embedding is not done here: the server holds no model, so `workers::query_embedding` asks a worker for the vector before any DB connection is held for the search.
//! Both use the same provider, so documents and queries share one vector space.

mod across;
mod health;
mod keyword;
mod postgres;
mod sqlite;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::{Alias, Expr, ExprTrait, JoinType, Query, SelectStatement};
use sea_orm::{ConnectionTrait, EntityTrait, FromQueryResult, QuerySelect, TransactionTrait};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{OptionExt, ResultExt, YorishiroError};
use crate::models::entity_entities::EntityRecord;
use crate::services::embedding::VectorSource;

pub(crate) use across::{AcrossResponse, search_across};
pub(crate) use health::{EmbeddingHealth, health_for_actor};

const DEFAULT_SEARCH_LIMIT: i64 = 10;
/// Nearest candidates fetched before the content filter and the limit apply.
const ANN_CANDIDATE_LIMIT: i64 = 1000;

/// How many records a search could have ranked but the default filter left out.
/// Semantic search counts embedded records of the entity type, and keyword search counts records that match every word.
#[derive(Debug, Clone, Copy)]
struct Excluded {
    count: u64,
    /// False when a scan limit was reached, so `count` is a lower bound.
    exact: bool,
}

/// How a search finds its results.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SearchMode {
    /// Rank by embedding similarity. This is the default and fails while embeddings are unavailable.
    #[default]
    Semantic,
    /// Match words in the entity data without embeddings; works while embeddings are being rebuilt.
    Keyword,
    /// Search semantically, and fall back to keyword search when semantic search is temporarily unavailable.
    Auto,
}

#[derive(Clone)]
pub struct SearchQuery {
    pub mode: SearchMode,
    /// Whether the entity type's `x-search-default-filter` applies when the caller passes no `filter`.
    pub use_default_filter: bool,
    /// The filter that narrows the candidates themselves, before the candidate limit: the type's default filter once it is resolved.
    pub prefilter: Option<Value>,
    pub entity_type: Option<String>,
    /// JSON containment filter applied to the nearest candidates, e.g. `{"status": "active"}`.
    pub filter: Option<Value>,
    pub limit: i64,
    /// Whether to blank each hit's data, keeping the hit itself.
    pub omit_data: bool,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self::new(None, None, None)
    }
}

impl SearchQuery {
    pub(crate) fn new(
        entity_type: Option<String>,
        filter: Option<Value>,
        limit: Option<i64>,
    ) -> Self {
        Self {
            mode: SearchMode::Semantic,
            use_default_filter: true,
            prefilter: None,
            entity_type,
            filter,
            limit: limit.unwrap_or(DEFAULT_SEARCH_LIMIT),
            omit_data: false,
        }
    }
}

pub(crate) async fn ensure_available(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(), YorishiroError> {
    if super::workspace_workspaces::embedding_reindexing(db, workspace_id).await? {
        return Err(search_generation_changed());
    }
    Ok(())
}

/// The message of the refusal a search gets while a workspace's embeddings are being replaced.
/// It is what tells that refusal apart from other `BackendUnavailable` errors.
const GENERATION_CHANGED_MESSAGE: &str = "workspace embeddings are changing; retry semantic search, or search with mode=auto or mode=keyword";

fn search_generation_changed() -> YorishiroError {
    YorishiroError::BackendUnavailable {
        message: GENERATION_CHANGED_MESSAGE.into(),
    }
}

async fn search_revisions(
    db: &impl ConnectionTrait,
    workspace_id: Uuid,
) -> Result<(i64, i64, Option<String>, Option<String>), YorishiroError> {
    use super::_entities::workspace_workspaces::{Column, Entity};
    Entity::find_by_id(workspace_id)
        .select_only()
        .columns([
            Column::EmbeddingRevision,
            Column::EmbeddingContentRevision,
            Column::EmbeddingModel,
            Column::EmbeddingSource,
        ])
        .into_tuple()
        .one(db)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))
}

/// What one search produced, before it is wrapped in a response.
struct Found {
    hits: Vec<SearchHit>,
    index: SearchIndex,
    default_filter: Option<Value>,
    excluded: Option<Excluded>,
    /// What ranked the hits: distances compare only between equal values. Absent for keyword search.
    embedding: Option<(String, VectorSource, std::sync::Arc<[f32]>)>,
}

/// Embeds the text once and runs every query of one workspace against it.
async fn search_text(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    text: &str,
    queries: &[SearchQuery],
) -> Result<Vec<Found>, YorishiroError> {
    let tenant_id = actor.tenant_id;
    let workspace_id = actor.require_workspace()?;
    let revision = super::workspace_workspaces::embedding_revision(&ctx.db, workspace_id).await?;
    // Wait for the worker without holding a workspace connection.
    let embedded =
        crate::workers::query_embedding::embed_query(ctx, tenant_id, workspace_id, text).await;
    // The endpoint in effect now, which a failed embedding cannot report.
    let effective = super::workspace_workspaces::effective_vector_source(ctx, workspace_id).await?;
    super::iam::session::WorkspaceSession::read(
        ctx,
        actor.clone(),
        super::iam::access::WorkspaceTarget::Workspace(workspace_id),
        super::iam::policy::Action::SearchEntities,
        async |session| {
            let txn = session.txn();
            let revisions = search_revisions(txn, workspace_id).await?;
            if revisions.0 != revision {
                return Err(search_generation_changed());
            }
            // Stored vectors from another endpoint are replaced soon, so a query that failed against them is temporary.
            if revisions.2.is_some() && !effective.accepts(revisions.3.as_deref()) {
                return Err(search_generation_changed());
            }
            let embedded = embedded?;
            // The licence can lapse during the provider call, so the vector's own endpoint is compared too.
            if revisions.2.as_ref().is_some_and(|expected| {
                expected != &embedded.model || !embedded.source.accepts(revisions.3.as_deref())
            }) {
                return Err(search_generation_changed());
            }
            let embedding = (
                embedded.model.clone(),
                embedded.source.clone(),
                std::sync::Arc::<[f32]>::from(embedded.vector.as_slice()),
            );
            let index = index_state(txn, workspace_id, revision).await?;
            let mut found = Vec::with_capacity(queries.len());
            for query in queries {
                let mut query = query.clone();
                query.prefilter = resolve_default_filter(txn, workspace_id, &query).await?;
                let started = std::time::Instant::now();
                let default_filter = query.prefilter.clone();
                let (hits, excluded) =
                    ranked_by_vector(txn, workspace_id, embedded.vector.clone(), query).await?;
                tracing::info!(
                    workspace_id = %workspace_id,
                    elapsed_ms = started.elapsed().as_millis(),
                    "database vector search finished"
                );
                found.push(Found {
                    hits,
                    index: index.clone(),
                    default_filter,
                    excluded,
                    embedding: Some(embedding.clone()),
                });
            }
            ensure_available(txn, workspace_id).await?;
            if search_revisions(txn, workspace_id).await? != revisions {
                return Err(search_generation_changed());
            }
            Ok(found)
        },
    )
    .await
}

/// The default filter an ordinary search applies: the named entity type's `x-search-default-filter`, unless the caller passed a filter or turned it off.
async fn resolve_default_filter(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    query: &SearchQuery,
) -> Result<Option<Value>, YorishiroError> {
    let Some(entity_type) = query.entity_type.as_deref() else {
        return Ok(None);
    };
    if !query.use_default_filter || query.filter.is_some() {
        return Ok(None);
    }
    match super::schema_schemas::get_workspace_schema(conn, workspace_id).await {
        Ok(schema) => Ok(schema
            .definition
            .entity_types
            .get(entity_type)
            .and_then(|def| def.search_default_filter.clone())),
        Err(YorishiroError::NotFound { .. }) => Ok(None),
        Err(error) => Err(error),
    }
}

async fn index_state(
    txn: &impl ConnectionTrait,
    workspace_id: Uuid,
    revision: i64,
) -> Result<SearchIndex, YorishiroError> {
    let indexing = super::queue_job_lifecycles::Entity::has_pending_embedding(txn, workspace_id)
        .await
        .internal()?;
    let failed_embeddings =
        super::entity_embeddings::count_failed_embeddings(txn, workspace_id, revision).await?;
    Ok(SearchIndex {
        workspace_id,
        embedding_revision: revision,
        indexing,
        has_failed_embeddings: failed_embeddings > 0,
        failed_embeddings,
    })
}

async fn keyword_text(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    text: &str,
    queries: &[SearchQuery],
) -> Result<Vec<Found>, YorishiroError> {
    let workspace_id = actor.require_workspace()?;
    super::iam::session::WorkspaceSession::read(
        ctx,
        actor.clone(),
        super::iam::access::WorkspaceTarget::Workspace(workspace_id),
        super::iam::policy::Action::SearchEntities,
        async |session| {
            let txn = session.txn();
            let revision =
                super::workspace_workspaces::embedding_revision(txn, workspace_id).await?;
            let index = index_state(txn, workspace_id, revision).await?;
            let mut found = Vec::with_capacity(queries.len());
            for query in queries {
                let mut query = query.clone();
                query.prefilter = resolve_default_filter(txn, workspace_id, &query).await?;
                let (mut hits, excluded) = keyword::search(txn, workspace_id, text, &query).await?;
                mark_retention(txn, workspace_id, &mut hits).await?;
                found.push(Found {
                    hits,
                    index: index.clone(),
                    default_filter: query.prefilter,
                    excluded,
                    embedding: None,
                });
            }
            Ok(found)
        },
    )
    .await
}

/// Why a semantic failure is one a keyword search can cover for, or `None` when it must reach the caller.
/// Only a refusal while embeddings are replaced and a provider that is busy or away are temporary.
/// A missing queue or a worker that rejected the query, such as a width mismatch, will fail again, so `auto` does not hide it.
fn temporary_unavailability(error: &YorishiroError) -> Option<&'static str> {
    match error {
        YorishiroError::BackendUnavailable { message } if message == GENERATION_CHANGED_MESSAGE => {
            Some("embeddings_changing")
        }
        YorishiroError::BackendUnavailable { message }
            if message.contains(crate::workers::query_embedding::TEMPORARY_LABEL) =>
        {
            Some("embedding_provider_unavailable")
        }
        YorishiroError::ProviderBusy { .. } | YorishiroError::ProviderUnreachable { .. } => {
            Some("embedding_provider_unavailable")
        }
        _ => None,
    }
}

pub(crate) async fn search_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    text: &str,
    query: SearchQuery,
    control_entity_id: Option<Uuid>,
    limiter: &crate::controllers::middleware::rate_limit::RateLimiter,
) -> Result<SearchResponse, SearchFailure> {
    let requested = query.mode;
    let workspace_id = super::iam::access::read_workspace(
        &ctx.db,
        actor,
        super::iam::policy::Action::SearchEntities,
    )
    .await?;
    let mut selected = actor.clone();
    selected.workspace_id = Some(workspace_id);
    let result = run_workspace(
        ctx,
        &selected,
        workspace_id,
        text,
        std::slice::from_ref(&query),
        limiter,
    )
    .await;
    let scope = ObservationScope {
        workspace_id,
        query_text: text.to_owned(),
        entity_type: query.entity_type,
        filter: query.filter,
        use_default_filter: query.use_default_filter,
        default_filter: None,
        requested_mode: requested,
        effective_mode: None,
        limit: std::cmp::max(query.limit, 1),
    };
    match result {
        Ok((mut found, mode, reason)) => {
            let found = found.pop().ok_or_else(|| {
                YorishiroError::Internal("search produced no result for its query".into())
            })?;
            let mut response = SearchResponse::new(found, scope, mode, reason, control_entity_id);
            if response.search.degraded {
                response.search.embedding_health =
                    health::observe_for_fallback(ctx, workspace_id).await;
            }
            Ok(response)
        }
        Err(
            error @ (YorishiroError::BackendUnavailable { .. }
            | YorishiroError::ProviderBusy { .. }
            | YorishiroError::ProviderUnreachable { .. }
            | YorishiroError::BackendUnsupported { .. }),
        ) => {
            let reason = temporary_unavailability(&error);
            Err(SearchFailure {
                error,
                observation: Some(Box::new(SearchObservation {
                    scope,
                    checked_at: Utc::now(),
                    outcome: SearchOutcome::Unavailable,
                    freshness: if reason == Some("embeddings_changing") {
                        SearchFreshness::Stale
                    } else {
                        SearchFreshness::Unknown
                    },
                    control: control_entity_id.map(|entity_id| SearchControl {
                        entity_id,
                        passed: None,
                    }),
                    unverified_shapes: vec!["requested_search"],
                    next_check: if requested == SearchMode::Keyword {
                        "retry_search"
                    } else {
                        "retry_search_or_try_keyword"
                    },
                })),
            })
        }
        Err(error) => Err(error.into()),
    }
}

/// Runs one workspace's queries in the mode they ask for, falling back to keyword search for all of them when `auto` allows it.
async fn run_workspace(
    ctx: &loco_rs::app::AppContext,
    selected: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    text: &str,
    queries: &[SearchQuery],
    limiter: &crate::controllers::middleware::rate_limit::RateLimiter,
) -> Result<(Vec<Found>, SearchMode, Option<&'static str>), YorishiroError> {
    let requested = queries.first().map_or_else(SearchMode::default, |q| q.mode);
    if requested == SearchMode::Keyword {
        return keyword_result(ctx, selected, text, queries, None).await;
    }
    match semantic_result(ctx, selected, workspace_id, text, queries, limiter).await {
        Ok(found) => Ok((found, SearchMode::Semantic, None)),
        Err(error) => match temporary_unavailability(&error) {
            Some(reason) if requested == SearchMode::Auto => {
                keyword_result(ctx, selected, text, queries, Some(reason)).await
            }
            _ => Err(error),
        },
    }
}

async fn semantic_result(
    ctx: &loco_rs::app::AppContext,
    selected: &crate::models::access_keys::AuthContext,
    workspace_id: Uuid,
    text: &str,
    queries: &[SearchQuery],
    limiter: &crate::controllers::middleware::rate_limit::RateLimiter,
) -> Result<Vec<Found>, YorishiroError> {
    ensure_available(&ctx.db, workspace_id).await?;
    crate::controllers::middleware::rate_limit::charge_search_tokens(limiter, workspace_id, text)?;
    let found = search_text(ctx, selected, text, queries).await?;
    if let Some(index) = found.first().map(|found| &found.index) {
        crate::controllers::middleware::access_log::noted(
            crate::models::iam::policy::Action::SearchEntities,
            &serde_json::json!({"workspace_id": index.workspace_id, "embedding_revision": index.embedding_revision, "indexing": index.indexing}),
        );
    }
    Ok(found)
}

async fn keyword_result(
    ctx: &loco_rs::app::AppContext,
    selected: &crate::models::access_keys::AuthContext,
    text: &str,
    queries: &[SearchQuery],
    fallback_reason: Option<&'static str>,
) -> Result<(Vec<Found>, SearchMode, Option<&'static str>), YorishiroError> {
    let found = keyword_text(ctx, selected, text, queries).await?;
    if let Some(index) = found.first().map(|found| &found.index) {
        crate::controllers::middleware::access_log::noted(
            crate::models::iam::policy::Action::SearchEntities,
            &serde_json::json!({"workspace_id": index.workspace_id, "mode": "keyword", "degraded": fallback_reason.is_some()}),
        );
    }
    Ok((found, SearchMode::Keyword, fallback_reason))
}

pub(crate) struct SearchFailure {
    pub(crate) error: YorishiroError,
    pub(crate) observation: Option<Box<SearchObservation>>,
}

impl From<YorishiroError> for SearchFailure {
    fn from(error: YorishiroError) -> Self {
        Self {
            error,
            observation: None,
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SearchResponse {
    hits: Vec<SearchHit>,
    index: SearchIndex,
    /// How the results were found, and whether the search fell back from the mode that was asked for.
    search: SearchInfo,
    observation: SearchObservation,
}

impl SearchResponse {
    fn new(
        found: Found,
        mut scope: ObservationScope,
        effective_mode: SearchMode,
        reason: Option<&'static str>,
        control_entity_id: Option<Uuid>,
    ) -> Self {
        scope.effective_mode = Some(effective_mode);
        scope.default_filter.clone_from(&found.default_filter);
        let control = control_entity_id.map(|entity_id| SearchControl {
            entity_id,
            passed: Some(found.hits.iter().any(|hit| hit.entity.id == entity_id)),
        });
        let empty = found.hits.is_empty();
        let next_check = if control
            .as_ref()
            .is_some_and(|control| control.passed == Some(false))
        {
            "check_query_type_filters_and_limit"
        } else if empty {
            "check_other_types_filters_or_modes"
        } else {
            "inspect_hits"
        };
        let mut unverified_shapes = vec!["outside_scope", "beyond_returned_hits"];
        if reason.is_some() {
            unverified_shapes.push("semantic_search");
        }
        let requested_mode = scope.requested_mode;
        Self {
            hits: found.hits,
            index: found.index,
            search: SearchInfo {
                requested_mode,
                effective_mode,
                degraded: reason.is_some(),
                reason,
                default_filter: found.default_filter,
                default_filter_excluded_count: found.excluded.map(|excluded| excluded.count),
                default_filter_excluded_count_exact: found.excluded.map(|excluded| excluded.exact),
                embedding_health: None,
            },
            observation: SearchObservation {
                scope,
                checked_at: Utc::now(),
                outcome: if empty {
                    SearchOutcome::Empty
                } else {
                    SearchOutcome::Hits
                },
                freshness: SearchFreshness::Current,
                control,
                unverified_shapes,
                next_check,
            },
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct SearchObservation {
    scope: ObservationScope,
    /// When this attempt finishes, including attempts that cannot run the search.
    checked_at: DateTime<Utc>,
    outcome: SearchOutcome,
    /// Freshness of the effective route, or of the attempted route if unavailable. This is not a guarantee of index coverage.
    freshness: SearchFreshness,
    control: Option<SearchControl>,
    /// Search shapes whose coverage this attempt cannot establish.
    unverified_shapes: Vec<&'static str>,
    next_check: &'static str,
}

#[derive(Serialize, schemars::JsonSchema)]
struct ObservationScope {
    workspace_id: Uuid,
    query_text: String,
    entity_type: Option<String>,
    filter: Option<Value>,
    use_default_filter: bool,
    /// The resolved filter, when it applies and the search runs.
    default_filter: Option<Value>,
    requested_mode: SearchMode,
    /// Absent if no route returns results.
    effective_mode: Option<SearchMode>,
    limit: i64,
}

#[derive(Serialize, schemars::JsonSchema)]
struct SearchControl {
    entity_id: Uuid,
    /// True if this ID appears in the returned hits, false if it does not, and null if the search cannot run.
    /// Even a pass checks just this record in this scope.
    passed: Option<bool>,
}

#[derive(Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SearchOutcome {
    Hits,
    /// This run returns zero hits. It does not prove absence.
    Empty,
    Unavailable,
}

#[derive(Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SearchFreshness {
    /// The route returns live results, which may still be incomplete.
    Current,
    /// The semantic route refuses to use an index that is being replaced.
    Stale,
    Unknown,
}

#[derive(Serialize, schemars::JsonSchema)]
struct SearchInfo {
    requested_mode: SearchMode,
    /// The mode that produced the hits. `keyword` hits have no distance and are ordered by most recent update.
    effective_mode: SearchMode,
    /// True when `auto` fell back to keyword search, so ranking is not by meaning.
    degraded: bool,
    /// Why the search fell back: `embeddings_changing` or `embedding_provider_unavailable`.
    reason: Option<&'static str>,
    /// The entity type's `x-search-default-filter` that narrowed this search; absent when none applied.
    /// Pass `filter` to replace it or `default_filter=false` to search without it.
    default_filter: Option<Value>,
    /// How many records the default filter kept out of this search; null when no default filter applied.
    /// Semantic search counts embedded records of the entity type, and keyword search counts records matching every word.
    /// Zero results with a positive count do not mean the records are absent.
    default_filter_excluded_count: Option<u64>,
    /// False when the count stopped at the scan limit, so it is a lower bound; null when no default filter applied.
    default_filter_excluded_count_exact: Option<bool>,
    /// What the server observed of embedding in this workspace, given only when the search fell back.
    #[serde(skip_serializing_if = "Option::is_none")]
    embedding_health: Option<EmbeddingHealth>,
}

#[derive(Serialize, schemars::JsonSchema, Clone)]
struct SearchIndex {
    workspace_id: Uuid,
    embedding_revision: i64,
    /// Document embedding jobs are pending in this workspace, so results can be incomplete.
    /// An idle queue does not certify coverage because jobs can fail.
    indexing: bool,
    /// A current document embedding failed and has not recovered in this workspace, regardless of the search filter.
    /// False means no known unresolved failure; it does not certify coverage.
    has_failed_embeddings: bool,
    /// How many documents are missing from semantic search because their embedding failed.
    /// `list_failed_embeddings` names them and gives each reason; `retry_failed_embeddings` queues them again.
    failed_embeddings: u64,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct SearchHit {
    pub entity: EntityRecord,
    /// Cosine distance (PostgreSQL `<=>` or sqlite-vec cosine distance).
    /// Closer to 0 means more similar.
    pub distance: Option<f64>,
    /// `reference` or `folded` when the record was demoted; absent for a record in ordinary use.
    pub retention: Option<super::entity_retention_events::RetentionState>,
}

/// Marks the hits that were demoted, so a reader does not take them as current.
async fn mark_retention(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    hits: &mut [SearchHit],
) -> Result<(), YorishiroError> {
    let ids = hits.iter().map(|hit| hit.entity.id).collect();
    let states = super::entity_retention_events::out_of_use(conn, workspace_id, ids).await?;
    for hit in hits {
        hit.retention = states.get(&hit.entity.id).copied();
    }
    Ok(())
}

#[derive(FromQueryResult)]
pub(crate) struct SearchRow {
    #[sea_orm(nested)]
    entity: EntityRecord,
    distance: Option<f64>,
    matches_filter: bool,
}

impl SearchRow {
    pub(crate) fn into_hit(self) -> SearchHit {
        SearchHit {
            entity: self.entity,
            distance: self.distance,
            retention: None,
        }
    }
}

/// Projection and workspace scope shared by every search mode.
fn entity_scope(workspace_id: Uuid, query: &SearchQuery) -> SelectStatement {
    use crate::models::_entities::entity_entities::{Column, Entity};
    let mut select = Query::select();
    select
        .columns(
            [
                Column::Id,
                Column::WorkspaceId,
                Column::SchemaId,
                Column::SchemaVersion,
                Column::EntityType,
                Column::Version,
                Column::Data,
                Column::Provenance,
                Column::CreatedAt,
                Column::UpdatedAt,
                Column::CreatedBy,
                Column::UpdatedBy,
            ]
            .map(|column| (Alias::new("e"), column)),
        )
        .from_as(Entity, Alias::new("e"))
        .and_where(Expr::col((Alias::new("e"), Column::WorkspaceId)).eq(workspace_id))
        .and_where(Expr::col((Alias::new("e"), Column::DeletedAt)).is_null());
    if let Some(entity_type) = &query.entity_type {
        select.and_where(Expr::col((Alias::new("e"), Column::EntityType)).eq(entity_type));
    }
    select
}

/// How many nearest candidates an exact scan keeps when a prefilter must be applied in Rust afterwards, so the filter does not starve the result.
const PREFILTERED_SCAN_LIMIT: u64 = 20_000;

/// Applies the prefilter to a scan that did not apply it in SQL, counting what it removed.
/// The scan is complete only when it returned fewer rows than [`PREFILTERED_SCAN_LIMIT`].
fn retain_prefiltered(query: &SearchQuery, rows: &mut Vec<SearchRow>) -> Option<Excluded> {
    query.prefilter.as_ref()?;
    let scanned = rows.len();
    rows.retain(|row| passes_prefilter(query, &row.entity.data));
    Some(Excluded {
        count: (scanned - rows.len()) as u64,
        exact: (scanned as u64) < PREFILTERED_SCAN_LIMIT,
    })
}

/// Whether `row` satisfies the prefilter, for backends that cannot push containment into SQL.
fn passes_prefilter(query: &SearchQuery, data: &Value) -> bool {
    query
        .prefilter
        .as_ref()
        .is_none_or(|filter| crate::models::json_containment::contains(data, filter))
}

/// Shared projection and workspace scope for vector search, which also refuses to run while the workspace is reindexing.
fn scoped_search(workspace_id: Uuid, query: &SearchQuery) -> SelectStatement {
    let mut select = entity_scope(workspace_id, query);
    let reindexing = Query::select()
        .expr(Expr::val(1))
        .from_as(Alias::new("workspace_workspaces"), Alias::new("w"))
        // Workspace is fixed above; an uncorrelated guard avoids distorting ANN join estimates.
        .and_where(Expr::col((Alias::new("w"), Alias::new("id"))).eq(workspace_id))
        .and_where(Expr::col((Alias::new("w"), Alias::new("embedding_reindexing"))).eq(true))
        .to_owned();
    select.and_where(Expr::exists(reindexing).not());
    select
}

fn join_embedding(select: &mut SelectStatement, table: &str, join: JoinType) {
    select.join_as(
        join,
        Alias::new(table),
        Alias::new("ee"),
        Expr::col((Alias::new("ee"), Alias::new("entity_id")))
            .equals((Alias::new("e"), Alias::new("id")))
            .and(
                Expr::col((Alias::new("ee"), Alias::new("workspace_id")))
                    .equals((Alias::new("e"), Alias::new("workspace_id"))),
            ),
    );
}

/// Validates a query against the workspace embedding dimensions.
pub(crate) async fn check_query_width(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    vector_len: usize,
) -> Result<(), YorishiroError> {
    use super::_entities::workspace_workspaces::{Column, Entity};
    use sea_orm::{ColumnTrait, QueryFilter};
    let dimensions = Entity::find()
        .select_only()
        .column(Column::EmbeddingDimensions)
        .filter(Column::Id.eq(workspace_id))
        .into_tuple::<Option<i32>>()
        .one(conn)
        .await
        .internal()?
        .or_not_found(format!("workspace {workspace_id} not found"))?;
    if let Some(expected) = dimensions
        && usize::try_from(expected).ok() != Some(vector_len)
    {
        return Err(YorishiroError::invalid_input(
            format!("workspace expects {expected} dimensions, query has {vector_len}"),
            "reindex the workspace with the selected embedding provider",
        ));
    }
    if vector_len == 0 {
        return Err(YorishiroError::invalid_input(
            "query embedding must not be empty",
            "configure a provider that returns a nonempty vector",
        ));
    }
    Ok(())
}

/// Searches a workspace by query vector.
///
/// The content filter and result limit apply after candidate selection.
pub async fn search_by_vector(
    conn: &(impl ConnectionTrait + TransactionTrait),
    workspace_id: Uuid,
    vector: Vec<f32>,
    query: SearchQuery,
) -> Result<Vec<SearchHit>, YorishiroError> {
    let (hits, _) = ranked_by_vector(conn, workspace_id, vector, query).await?;
    Ok(hits)
}

/// [`search_by_vector`], also counting what the default filter left out.
async fn ranked_by_vector(
    conn: &(impl ConnectionTrait + TransactionTrait),
    workspace_id: Uuid,
    vector: Vec<f32>,
    query: SearchQuery,
) -> Result<(Vec<SearchHit>, Option<Excluded>), YorishiroError> {
    super::entity_embeddings::validate_vector(&vector, vector.len())?;
    ensure_available(conn, workspace_id).await?;
    check_query_width(conn, workspace_id, vector.len()).await?;
    let backend = conn.get_database_backend();
    let (mut rows, excluded) = match backend {
        sea_orm::DatabaseBackend::Postgres => {
            postgres::candidates(conn, workspace_id, vector, &query).await?
        }
        sea_orm::DatabaseBackend::Sqlite => {
            sqlite::candidates(conn, workspace_id, &vector, &query).await?
        }
        _ => {
            return Err(YorishiroError::BackendUnsupported {
                message: "vector search is not supported on this database backend".into(),
            });
        }
    };
    rows.retain(|row| row.matches_filter && row.distance.is_some_and(f64::is_finite));
    rows.sort_by(|a, b| {
        a.distance
            .unwrap_or(f64::INFINITY)
            .total_cmp(&b.distance.unwrap_or(f64::INFINITY))
            .then_with(|| a.entity.id.cmp(&b.entity.id))
    });
    let limit = std::cmp::max(query.limit, 1);
    rows.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let mut hits: Vec<SearchHit> = rows.into_iter().map(SearchRow::into_hit).collect();
    if query.omit_data {
        for hit in &mut hits {
            hit.entity.data = Value::Null;
        }
    }
    mark_retention(conn, workspace_id, &mut hits).await?;
    Ok((hits, excluded))
}

/// Builds the production vector candidate query for execution or EXPLAIN diagnostics.
pub fn vector_candidates_query(
    backend: sea_orm::DatabaseBackend,
    workspace_id: Uuid,
    vector: Vec<f32>,
    query: &SearchQuery,
) -> Result<SelectStatement, YorishiroError> {
    super::entity_embeddings::validate_vector(&vector, vector.len())?;
    Ok(match backend {
        sea_orm::DatabaseBackend::Sqlite => sqlite::vector_candidates(workspace_id, &vector, query),
        _ => postgres::vector_candidates(workspace_id, vector, query),
    })
}
