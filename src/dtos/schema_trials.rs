use serde::Deserialize;
use uuid::Uuid;

use crate::models::schema_trials::{TrialInput, TrialQuery, TrialStatus};

/// One time the existing types or choices did not fit.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordTrialRequest {
    /// The entity type the gap is in, or the new type's name when a whole type is tried.
    pub(crate) entity_type: String,
    /// The field tried on that type, or the field whose choice is tried. Omit for a whole type.
    pub(crate) field: Option<String>,
    /// The choice tried for `field`.
    pub(crate) choice: Option<String>,
    /// What it would mean. Kept from the first sighting.
    pub(crate) description: Option<String>,
    /// One word naming the scene, such as `chat` or `search`.
    pub(crate) scene: String,
    /// Why the existing types or choices did not fit.
    pub(crate) reason: String,
    /// A record that showed the gap.
    pub(crate) entity_id: Option<Uuid>,
}

impl From<RecordTrialRequest> for TrialInput {
    fn from(request: RecordTrialRequest) -> Self {
        Self {
            entity_type: request.entity_type,
            field: request.field,
            choice: request.choice,
            description: request.description,
            scene: request.scene,
            reason: request.reason,
            entity_id: request.entity_id,
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct TrialListParams {
    /// `trial`, `adopted` or `shelved`; all of them when omitted.
    pub(crate) status: Option<TrialStatus>,
    pub(crate) entity_type: Option<String>,
    /// True keeps trials seen in two or more scenes, the candidates to adopt; false keeps the rest.
    pub(crate) recurred: Option<bool>,
    #[serde(flatten)]
    pub(crate) page: crate::dtos::common::PageParams,
}

impl From<TrialListParams> for TrialQuery {
    fn from(params: TrialListParams) -> Self {
        Self {
            status: params.status,
            entity_type: params.entity_type,
            recurred: params.recurred,
            page: params.page.into(),
        }
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecideTrialRequest {
    /// `adopted`, `shelved`, or `trial` to watch it again.
    pub(crate) status: TrialStatus,
    /// Why this was decided.
    pub(crate) reason: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct TrialIdPath {
    pub(crate) trial_id: Uuid,
}
