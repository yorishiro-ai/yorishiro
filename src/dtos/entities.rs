use crate::models::entity_entities;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateEntityRequest {
    /// The entity conforms to the workspace's schema, at its current active version.
    #[expect(clippy::doc_markdown, reason = "MCP exposes this description verbatim")]
    /// entity_type name declared in the schema.
    pub entity_type: String,
    /// Entity body (JSON object) conforming to the schema's `fields` definition.
    pub data: Value,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct FillDefaultsResponse {
    pub(crate) migration_job_id: Uuid,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct UndoResponse {
    pub(crate) migration_job_id: Uuid,
    pub(crate) snapshot_job_id: Uuid,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RecallParams {
    /// Maximum number of relations to consider per node (defaults to 20).
    limit: Option<i64>,
    /// Include every field of neighboring entities (defaults to false).
    full: Option<bool>,
    /// Number of hops to traverse (defaults to 1, maximum 3).
    depth: Option<i64>,
}

impl From<RecallParams> for crate::models::recall::RecallQuery {
    fn from(params: RecallParams) -> Self {
        let defaults = Self::default();
        Self {
            limit: params.limit.unwrap_or(defaults.limit),
            full: params.full.unwrap_or(defaults.full),
            depth: params.depth.unwrap_or(defaults.depth),
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateEntityRequest {
    #[schemars(with = "serde_json::Map<String, Value>")]
    pub(crate) data: Value,
    /// The entity's `updated_at` as the client read it; a mismatch is refused with a conflict so a stale writer cannot clobber a newer write.
    #[serde(default)]
    pub(crate) expected_updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ListEntitiesParams {
    pub entity_type: Option<String>,
    /// JSON-encoded containment filter, e.g. `{"status":"active"}`.
    #[schemars(extend("x-yorishiro-json-query" = true))]
    pub filter: Option<String>,
    /// Restricts results to entities created against this schema version.
    #[serde(default, deserialize_with = "crate::dtos::common::number_or_text")]
    #[schemars(with = "Option<i32>")]
    pub schema_version: Option<i32>,
    #[serde(flatten)]
    pub page: crate::dtos::common::PageParams,
}

impl From<CreateEntityRequest> for entity_entities::CreateEntityInput {
    fn from(request: CreateEntityRequest) -> Self {
        Self {
            entity_type: request.entity_type,
            data: request.data,
        }
    }
}

impl TryFrom<ListEntitiesParams> for entity_entities::ListEntitiesQuery {
    type Error = crate::YorishiroError;

    fn try_from(params: ListEntitiesParams) -> Result<Self, Self::Error> {
        Ok(Self {
            entity_type: params.entity_type,
            filter: crate::dtos::common::parse_filter_param(params.filter)?,
            schema_version: params.schema_version,
            page: params.page.into(),
        })
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct ReindexResponse {
    /// The ID of the queued migration job.
    pub(crate) migration_job_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct EntityVersionPath {
    pub(crate) entity_id: Uuid,
    pub(crate) version: i32,
}
