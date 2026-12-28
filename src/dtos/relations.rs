use crate::models::entity_relations::{self, DemotionReason, RelationStatus};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRelationRequest {
    pub source_id: Uuid,
    pub target_id: Uuid,
    #[expect(clippy::doc_markdown, reason = "MCP exposes this description verbatim")]
    /// relation_type name declared in the schema's `relation_types` definition.
    pub relation_type: String,
    /// Arbitrary properties attached to the relation (JSON object, defaults to an empty object if omitted).
    pub properties: Option<Value>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub struct ListRelationsParams {
    pub source_id: Option<Uuid>,
    pub target_id: Option<Uuid>,
    pub relation_type: Option<String>,
    /// Restricts the listing to one state.
    /// Omitted, every state is listed.
    pub status: Option<RelationStatus>,
    /// Restricts the listing to stale (`true`) or non-stale (`false`) reference snapshots.
    pub stale: Option<bool>,
    #[serde(flatten)]
    pub page: crate::dtos::common::PageParams,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct StaleRelationsParams {
    /// Reports this relation type only, totals included.
    pub(crate) relation_type: Option<String>,
    #[serde(flatten)]
    pub(crate) page: crate::dtos::common::PageParams,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateRelationRequest {
    /// `active`, `deprecated`, `archived`, or `reference`.
    /// Traversal follows `active` relations only; `reference` marks a weakened, reference-only relation. Demoting to `reference` requires `demotion_reason`.
    pub(crate) status: Option<RelationStatus>,
    /// Records a verification stamp: the server stores this method, the authenticated actor, and the current time.
    pub(crate) verification_method: Option<String>,
    /// Date after which the relation should be doubted or checked again (YYYY-MM-DD).
    pub(crate) doubt_after: Option<chrono::NaiveDate>,
    /// Kind of reason for demoting to `reference`: `evidence_unavailable`, `source_changed`, `verification_failed`, or `other`.
    pub(crate) demotion_reason: Option<DemotionReason>,
    /// When true, records the referenced target's current version and updated time as a fresh reference snapshot.
    pub(crate) refresh_reference: Option<bool>,
}

impl From<CreateRelationRequest> for entity_relations::CreateRelationInput {
    fn from(request: CreateRelationRequest) -> Self {
        Self {
            source_id: request.source_id,
            target_id: request.target_id,
            relation_type: request.relation_type,
            properties: request.properties.unwrap_or_else(|| serde_json::json!({})),
        }
    }
}

impl From<ListRelationsParams> for entity_relations::ListRelationsQuery {
    fn from(params: ListRelationsParams) -> Self {
        Self {
            source_id: params.source_id,
            target_id: params.target_id,
            relation_type: params.relation_type,
            status: params.status,
            stale: params.stale,
            page: params.page.into(),
        }
    }
}
