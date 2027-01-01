use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::entity_reference_counts::ReferenceOutcome;

/// One declared reference outcome, for one record.
#[derive(Deserialize, Serialize, schemars::JsonSchema)]
pub(crate) struct ReferenceDeclaration {
    /// The record the reference was about.
    pub(crate) entity_id: Uuid,
    /// One word naming the scene, such as `chat` or `search`.
    pub(crate) scene: String,
    pub(crate) outcome: ReferenceOutcome,
    /// The record version the caller saw, when it knows it.
    pub(crate) version: Option<i32>,
}

/// A batch of declarations, recorded together.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RecordReferencesRequest {
    pub(crate) references: Vec<ReferenceDeclaration>,
    /// The scene arrival these outcomes close; `references` may then be empty.
    pub(crate) arrival_id: Option<Uuid>,
}

/// A scene that was reached.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RecordSceneArrivalRequest {
    /// One word naming the scene.
    pub(crate) scene: String,
    /// The records at hand, each at the version seen; empty when the scene had no material.
    #[serde(default)]
    pub(crate) materials: Vec<crate::models::scene_arrivals::Material>,
    /// A trial of a stopped rule: its outcomes never count towards the records.
    #[serde(default)]
    pub(crate) shadow: bool,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SceneArrivalQuery {
    /// Restrict to one scene.
    pub(crate) scene: Option<String>,
}

/// Query of the batch summary: either `entity_ids`, or an inventory of the workspace's records.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SummaryQuery {
    /// Comma-separated record IDs, at most 100.
    /// Omit to take an inventory of the workspace instead. Cannot be combined with `entity_type`, `never_referenced`, `last_used_before`, `limit` or `offset`.
    #[serde(default, deserialize_with = "comma_separated")]
    #[schemars(with = "Option<String>")]
    pub(crate) entity_ids: Option<Vec<Uuid>>,
    /// Inventory only: restrict to one entity type.
    pub(crate) entity_type: Option<String>,
    /// Inventory only: keep records with no declaration of any kind, as opposed to declared but ignored.
    #[serde(default)]
    pub(crate) never_referenced: bool,
    /// Inventory only: keep records not used, and not the reason for a changed decision, since this time (RFC 3339); records never used qualify.
    pub(crate) last_used_before: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(flatten)]
    pub(crate) page: crate::dtos::common::PageParams,
}

impl TryFrom<SummaryQuery> for crate::models::entity_reference_counts::SummarySelection {
    type Error = crate::YorishiroError;

    fn try_from(query: SummaryQuery) -> Result<Self, Self::Error> {
        let narrowed = query.entity_type.is_some()
            || query.never_referenced
            || query.last_used_before.is_some()
            || query.page.limit.is_some()
            || query.page.offset.is_some();
        match query.entity_ids {
            Some(_) if narrowed => Err(crate::YorishiroError::invalid_input(
                "entity_ids cannot be combined with inventory filters",
                "pass entity_ids alone, or omit it and use the filters",
            )),
            Some(ids) => Ok(Self::Ids(ids)),
            None => Ok(Self::Inventory(
                crate::models::entity_reference_counts::InventoryQuery {
                    entity_type: query.entity_type,
                    never_referenced: query.never_referenced,
                    last_used_before: query.last_used_before,
                    page: query.page.into(),
                },
            )),
        }
    }
}

fn comma_separated<'de, D>(deserializer: D) -> Result<Option<Vec<Uuid>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(value) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    value
        .split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| Uuid::parse_str(part.trim()).map_err(serde::de::Error::custom))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}
