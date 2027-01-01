use serde::Deserialize;

use crate::models::entity_retention_events::{CandidateKind, CandidateQuery, RetentionEvent};

/// One decision or observation about how a record is kept.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordRetentionRequest {
    /// `reviewed`, `demoted`, `folded`, `restored`, `needed` or `dismissed`.
    pub(crate) event: RetentionEvent,
    /// Why.
    pub(crate) reason: String,
    /// With `demoted`: what would bring the record back.
    pub(crate) revisit_when: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CandidateParams {
    /// `demote` names records in ordinary use; `restore` names demoted or folded ones.
    pub(crate) kind: CandidateKind,
    /// For `demote`: days without a declared changed decision, 1 to 3650 (default 90).
    #[serde(default, deserialize_with = "crate::dtos::common::number_or_text")]
    #[schemars(with = "Option<u32>")]
    pub(crate) quiet_days: Option<u32>,
    pub(crate) entity_type: Option<String>,
    #[serde(flatten)]
    pub(crate) page: crate::dtos::common::PageParams,
}

impl From<CandidateParams> for CandidateQuery {
    fn from(params: CandidateParams) -> Self {
        Self {
            kind: params.kind,
            quiet_days: params.quiet_days,
            entity_type: params.entity_type,
            page: params.page.into(),
        }
    }
}
