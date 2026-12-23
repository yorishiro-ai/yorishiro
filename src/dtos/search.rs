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
    /// Omit the entity data from each result.
    #[serde(default)]
    pub(crate) omit_data: bool,
}
