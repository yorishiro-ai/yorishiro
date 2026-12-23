use serde::Deserialize;
use uuid::Uuid;

use crate::models::entity_reference_counts::{ReferenceInput, ReferenceOutcome};

/// One declared reference outcome, for one record.
#[derive(Deserialize, schemars::JsonSchema)]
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
}

impl From<RecordReferencesRequest> for Vec<ReferenceInput> {
    fn from(request: RecordReferencesRequest) -> Self {
        request
            .references
            .into_iter()
            .map(|reference| ReferenceInput {
                entity_id: reference.entity_id,
                scene: reference.scene,
                outcome: reference.outcome,
                version: reference.version,
            })
            .collect()
    }
}

/// Query of the batch summary: `entity_ids` as a comma-separated list.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SummaryQuery {
    /// Comma-separated record IDs.
    #[serde(deserialize_with = "comma_separated")]
    #[schemars(with = "String")]
    pub(crate) entity_ids: Vec<Uuid>,
}

fn comma_separated<'de, D>(deserializer: D) -> Result<Vec<Uuid>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    value
        .split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| Uuid::parse_str(part.trim()).map_err(serde::de::Error::custom))
        .collect()
}
