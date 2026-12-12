use std::collections::BTreeMap;

use chrono::DateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::data::time::Timezone;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateWorkspaceRequest {
    /// Immutable name unique within the tenant, ignoring case. Omit to generate a name.
    pub(crate) name: Option<String>,
    /// Tags for the new workspace; `Name` is its display name.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, String>,
    /// Explicit operational cap on entities, independent of any additional deployment policy.
    /// Omit for no explicit cap.
    pub(crate) max_entities: Option<i32>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WorkspaceDetail {
    #[serde(rename = "workspace_id")]
    pub(crate) id: Uuid,
    pub(crate) tenant_id: Uuid,
    pub(crate) yrn: String,
    pub(crate) name: String,
    #[schemars(with = "BTreeMap<String, String>")]
    pub(crate) resource_tags: serde_json::Value,
    pub(crate) max_entities: Option<i32>,
    pub(crate) effective_max_entities: Option<i32>,
    pub(crate) schema_id: Option<Uuid>,
    pub(crate) versioning: crate::models::workspace_workspaces::WorkspaceVersioning,
    /// The embedding the workspace uses: its stamp, else its own provider, else the deployment default.
    pub(crate) embedding_model: Option<String>,
    pub(crate) embedding_dimensions: Option<i32>,
    pub(crate) created_at: DateTime<Timezone>,
    pub(crate) entity_count: i64,
    pub(crate) relation_count: i64,
    /// Currently *active* schemas only, which is one or none, not a raw row count, which would also include archived versions.
    pub(crate) schema_count: i64,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateWorkspaceRequest {
    /// Set the manual entity cap; null clears it and omission leaves it unchanged.
    #[serde(default)]
    pub(crate) max_entities: crate::dtos::common::NullableUpdate<i32>,
    /// Case-sensitive tag changes. `Name` is the display name; omission keeps a key and null removes it.
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, Option<String>>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutWorkspaceVersioningRequest {
    /// `enabled` starts versioning; `suspended` pauses it without discarding history.
    /// Once enabled, the workspace cannot return to `disabled`.
    pub(crate) versioning: crate::models::workspace_workspaces::WorkspaceVersioning,
}
