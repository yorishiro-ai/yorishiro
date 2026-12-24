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

impl CreateWorkspaceRequest {
    /// A name that cannot be a fixed name is a display name: it becomes the `Name` tag and a name is generated.
    pub(crate) fn fold_legacy(&mut self) {
        let Some(name) = self.name.take_if(|name| {
            crate::models::iam::names::validate_name(
                "workspace",
                name,
                crate::models::iam::names::MAX_WORKSPACE_NAME_CHARS,
            )
            .is_err()
        }) else {
            return;
        };
        if name.trim().is_empty() {
            self.name = Some(name);
            return;
        }
        crate::dtos::legacy::name_into_tags(&mut self.resource_tags, "name", Some(name));
    }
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
    /// Entities missing from semantic search because their embedding failed; zero when every embedding succeeded.
    /// `list_failed_embeddings` names them with reasons and `retry_failed_embeddings` queues them again.
    pub(crate) failed_embeddings: u64,
}

/// What `delete_workspace` would remove and whether it would be refused right now; nothing is changed.
/// The numbers are advisory: they are read at one moment, and writes that land before a later delete change what it removes.
#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct WorkspaceDeletionPreview {
    #[serde(rename = "workspace_id")]
    pub(crate) id: Uuid,
    /// Entity rows that deletion removes, including deleted entities a versioned workspace still keeps so they can be restored.
    pub(crate) entity_count: i64,
    /// Relations that deletion removes.
    pub(crate) relation_count: i64,
    /// Schema versions that deletion removes, archived ones included.
    pub(crate) schema_count: i64,
    /// Always false: a deleted workspace and its data cannot be restored through the API.
    pub(crate) reversible: bool,
    /// False when `delete_workspace` would be refused for the caller, for the reason in `blocked_reason`: missing permission or the tenant's last workspace.
    /// Schema forks that still reference the workspace are checked only when the delete runs.
    pub(crate) can_delete: bool,
    /// Why deletion would be refused; absent when it would not.
    pub(crate) blocked_reason: Option<String>,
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
    /// Legacy display name; sent as the `Name` tag instead.
    #[serde(default)]
    #[schemars(skip)]
    pub(crate) name: Option<String>,
    /// Legacy flag; `max_entities` alone now replaces the cap.
    #[serde(default)]
    #[schemars(skip)]
    pub(crate) replace_max_entities: Option<bool>,
}

impl UpdateWorkspaceRequest {
    pub(crate) fn fold_legacy(&mut self) {
        crate::dtos::legacy::name_change_into_tags(
            &mut self.resource_tags,
            "name",
            self.name.take(),
        );
        crate::dtos::legacy::replace_flag(
            "replace_max_entities",
            self.replace_max_entities.take(),
            &mut self.max_entities,
        );
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutWorkspaceVersioningRequest {
    /// `enabled` starts versioning; `suspended` pauses it without discarding history.
    /// Once enabled, the workspace cannot return to `disabled`.
    pub(crate) versioning: crate::models::workspace_workspaces::WorkspaceVersioning,
}
