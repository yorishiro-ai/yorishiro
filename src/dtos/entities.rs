use crate::models::entity_entities;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(crate) const REPLACE_ENTITY_DATA_DESCRIPTION: &str =
    "Replace all entity fields. Omitted fields are removed.";
pub(crate) const MERGE_ENTITY_DATA_DESCRIPTION: &str = "Apply an RFC 7396 merge patch object. Omitted fields are retained, null deletes a field, and arrays are replaced as a whole.";
pub(crate) const ENTITY_PROVENANCE_DESCRIPTION: &str =
    "Replace provenance when supplied with data. Omit it to retain the stored metadata.";
pub(crate) const ENTITY_PRECONDITION_DESCRIPTION: &str = "Pass the entity's updated_at from a prior read as expected_updated_at. A mismatch returns a conflict.";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateEntityRequest {
    /// The entity conforms to the workspace's schema, at its current active version.
    #[expect(clippy::doc_markdown, reason = "MCP exposes this description verbatim")]
    /// entity_type name declared in the schema.
    pub entity_type: String,
    /// Entity body (JSON object) conforming to the schema's `fields` definition.
    pub data: Value,
    /// Optional provenance metadata: origin kind, usable scope, invalidating events, and unseen scopes with reasons.
    #[serde(default)]
    pub provenance: Option<entity_entities::EntityProvenance>,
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
    #[schemars(with = "serde_json::Map<String, Value>", description = REPLACE_ENTITY_DATA_DESCRIPTION)]
    pub(crate) data: Value,
    #[schemars(description = ENTITY_PROVENANCE_DESCRIPTION)]
    #[serde(default)]
    pub(crate) provenance: Option<entity_entities::EntityProvenance>,
    #[schemars(description = ENTITY_PRECONDITION_DESCRIPTION)]
    #[serde(default)]
    pub(crate) expected_updated_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct PatchEntityParams {
    /// Validate the result against the active schema version and move the entity to it, so fields that version added can be written.
    #[serde(default)]
    pub(crate) to_active_schema: bool,
    #[schemars(description = ENTITY_PRECONDITION_DESCRIPTION)]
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
    /// Omit the entity data from each result.
    #[serde(default)]
    pub omit_data: bool,
    /// Top-level data field containing a date. Requires `due_on_or_before`.
    pub due_date_field: Option<String>,
    /// Include dates on or before this day (YYYY-MM-DD). Requires `due_date_field`.
    pub due_on_or_before: Option<chrono::NaiveDate>,
    /// The timestamp to sort by: `created_at` (default) or `updated_at`.
    pub order_by: Option<entity_entities::EntityOrderBy>,
    /// `desc` (default, newest first) or `asc`.
    pub order: Option<entity_entities::SortDirection>,
    #[serde(flatten)]
    pub page: crate::dtos::common::PageParams,
}

/// The filters of `list_entities` with a cursor instead of an offset, so a caller can read a large listing in pages and learn its size.
#[derive(Deserialize, schemars::JsonSchema)]
pub struct ListEntityPageParams {
    pub entity_type: Option<String>,
    /// JSON-encoded containment filter, e.g. `{"status":"active"}`.
    #[schemars(extend("x-yorishiro-json-query" = true))]
    pub filter: Option<String>,
    /// Restricts results to entities created against this schema version.
    #[serde(default, deserialize_with = "crate::dtos::common::number_or_text")]
    #[schemars(with = "Option<i32>")]
    pub schema_version: Option<i32>,
    /// Omit the entity data from each result.
    #[serde(default)]
    pub omit_data: bool,
    /// Top-level data field containing a date. Requires `due_on_or_before`.
    pub due_date_field: Option<String>,
    /// Include dates on or before this day (YYYY-MM-DD). Requires `due_date_field`.
    pub due_on_or_before: Option<chrono::NaiveDate>,
    /// The timestamp to sort by: `created_at` (default) or `updated_at`.
    pub order_by: Option<entity_entities::EntityOrderBy>,
    /// `desc` (default, newest first) or `asc`.
    pub order: Option<entity_entities::SortDirection>,
    /// Page size, from 1 to 500 (default 50).
    #[serde(default, deserialize_with = "crate::dtos::common::number_or_text")]
    #[schemars(with = "Option<i64>")]
    pub limit: Option<i64>,
    /// The `next_cursor` of the previous page. Keep the filters, `order_by` and `order` the same.
    pub cursor: Option<String>,
    /// Also count every matching entity, which can be slow in a large workspace.
    #[serde(default)]
    pub include_total: bool,
}

impl ListEntityPageParams {
    pub(crate) const DEFAULT_PAGE_SIZE: i64 = 50;
    pub(crate) const MAX_PAGE_SIZE: i64 = 500;

    /// The page size, bounded.
    pub(crate) fn page_size(&self) -> i64 {
        self.limit
            .unwrap_or(Self::DEFAULT_PAGE_SIZE)
            .clamp(1, Self::MAX_PAGE_SIZE)
    }
}

impl TryFrom<ListEntityPageParams> for entity_entities::ListEntitiesQuery {
    type Error = crate::YorishiroError;

    fn try_from(params: ListEntityPageParams) -> Result<Self, Self::Error> {
        let order_by = params.order_by.unwrap_or_default();
        let direction = params.order.unwrap_or_default();
        let after = params
            .cursor
            .as_deref()
            .map(|cursor| entity_entities::EntityCursor::decode(cursor, order_by, direction))
            .transpose()?;
        let mut query: Self = ListEntitiesParams {
            entity_type: params.entity_type,
            filter: params.filter,
            schema_version: params.schema_version,
            omit_data: params.omit_data,
            due_date_field: params.due_date_field,
            due_on_or_before: params.due_on_or_before,
            order_by: Some(order_by),
            order: Some(direction),
            page: crate::dtos::common::PageParams::default(),
        }
        .try_into()?;
        query.after = after;
        Ok(query)
    }
}

impl From<CreateEntityRequest> for entity_entities::CreateEntityInput {
    fn from(request: CreateEntityRequest) -> Self {
        Self {
            entity_type: request.entity_type,
            data: request.data,
            provenance: request.provenance,
        }
    }
}

impl TryFrom<ListEntitiesParams> for entity_entities::ListEntitiesQuery {
    type Error = crate::YorishiroError;

    fn try_from(params: ListEntitiesParams) -> Result<Self, Self::Error> {
        let due = match (params.due_date_field, params.due_on_or_before) {
            (None, None) => None,
            (Some(field), Some(date)) if !field.trim().is_empty() => Some((field, date)),
            _ => {
                return Err(crate::YorishiroError::invalid_input(
                    "provide both a non-empty due_date_field and due_on_or_before",
                    "due_on_or_before uses YYYY-MM-DD",
                ));
            }
        };
        Ok(Self {
            entity_type: params.entity_type,
            filter: crate::dtos::common::parse_filter_param(params.filter)?,
            schema_version: params.schema_version,
            omit_data: params.omit_data,
            due,
            page: params.page.into(),
            order_by: params.order_by.unwrap_or_default(),
            direction: params.order.unwrap_or_default(),
            after: None,
        })
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ListFailedEmbeddingsParams {
    #[serde(flatten)]
    pub(crate) page: crate::dtos::common::PageParams,
}

#[derive(Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RetryFailedEmbeddingsRequest {
    /// Also queue failures that retrying the same text cannot fix, such as a document longer than the model accepts.
    /// Leave false to retry only what can succeed unchanged.
    #[serde(default)]
    pub(crate) include_permanent: bool,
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

/// Selects the records one bulk patch writes.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BulkPatchRequest {
    /// Restricts the patch to these records; empty means every record the rest of the selection matches.
    #[serde(default)]
    pub(crate) entity_ids: Vec<Uuid>,
    /// Restricts the patch to one entity type.
    pub(crate) entity_type: Option<String>,
    /// JSON-encoded containment filter, e.g. `{"status":"active"}`.
    #[schemars(extend("x-yorishiro-json-query" = true))]
    pub(crate) filter: Option<String>,
    /// JSON Merge Patch applied to each record's data.
    pub(crate) patch: serde_json::Map<String, Value>,
}

/// One record and the merge patch for its own data.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntityPatchItem {
    pub(crate) entity_id: Uuid,
    /// JSON Merge Patch applied to this record's data.
    pub(crate) patch: serde_json::Map<String, Value>,
}

/// A different patch for each of up to 100 records.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchEachRequest {
    pub(crate) patches: Vec<EntityPatchItem>,
}

/// What a per-record patch wrote and what it did not.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct PatchEachResponse {
    pub(crate) updated: usize,
    pub(crate) failed: usize,
    /// One entry per record, in the order sent, saying whether it was written and why not.
    pub(crate) results: Vec<entity_entities::EntityPatchOutcome>,
}

/// What one bulk patch wrote.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct BulkPatchResponse {
    pub(crate) updated: usize,
}

/// A draft rewrite of a record, to check before writing it.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct PreviewThinningRequest {
    /// The whole `data` the rewrite would store.
    pub(crate) data: serde_json::Map<String, Value>,
    /// The provenance the rewrite would store; omit to keep the stored one.
    pub(crate) provenance: Option<entity_entities::EntityProvenance>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetEntitiesRequest {
    /// The entities to read, at least one and at most 100. Results keep this order.
    pub(crate) entity_ids: Vec<Uuid>,
    /// Omit the entity data from each record.
    #[serde(default)]
    pub(crate) omit_data: bool,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct GetEntitiesResponse {
    pub(crate) results: Vec<entity_entities::EntityReadOutcome>,
}
