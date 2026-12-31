use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SearchEntitiesParams {
    pub(crate) query_text: String,
    pub(crate) entity_type: Option<String>,
    /// JSON-encoded containment filter, e.g. `{"status":"active"}`.
    #[schemars(extend("x-yorishiro-json-query" = true))]
    pub(crate) filter: Option<String>,
    /// Maximum number of results requested (defaults to 10). Search considers at most 1,000 candidates.
    pub(crate) limit: Option<i64>,
    /// `semantic` (default) ranks by meaning and fails while embeddings are unavailable.
    /// `keyword` matches every word in the entity data without embeddings.
    /// `auto` searches semantically and falls back to keyword search when semantic search is temporarily unavailable; `search.degraded` says so.
    pub(crate) mode: Option<crate::models::search::SearchMode>,
    /// Set to false to search without the entity type's `x-search-default-filter`.
    /// The default filter applies only when `entity_type` is given and `filter` is not.
    pub(crate) default_filter: Option<bool>,
    /// An entity expected in the results for this query. Checks the returned hits without widening the search.
    pub(crate) control_entity_id: Option<uuid::Uuid>,
    /// Omit the entity data from each result.
    #[serde(default)]
    pub(crate) omit_data: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchAcrossRequest {
    pub(crate) query_text: String,
    /// Workspaces to search, at most 10. Omit to search the selected workspace.
    pub(crate) workspace_ids: Option<Vec<uuid::Uuid>>,
    /// Entity types to search separately in each workspace, at most 10, each with its own default filter. Omit to search all types together.
    pub(crate) entity_types: Option<Vec<String>>,
    /// JSON containment filter applied to every scope, e.g. `{"status":"active"}`.
    pub(crate) filter: Option<serde_json::Map<String, serde_json::Value>>,
    /// Maximum number of results per workspace and entity type (defaults to 10).
    pub(crate) limit: Option<i64>,
    /// As in `search_entities`: `semantic` (default), `keyword` or `auto`.
    pub(crate) mode: Option<crate::models::search::SearchMode>,
    /// Set to false to search without each entity type's `x-search-default-filter`.
    pub(crate) default_filter: Option<bool>,
    /// Omit the entity data from each result.
    #[serde(default)]
    pub(crate) omit_data: bool,
}
