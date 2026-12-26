//! Enterprise schema operations layered over the community schema model.

use chrono::{DateTime, Utc};
use serde::Serialize;
use uuid::Uuid;

pub mod merge;
mod origin;
mod query;

pub(crate) use merge::MergePlan;
pub(crate) use origin::{merge_apply_for_actor, merge_preview_for_actor};
pub(crate) use query::list_for_actor;

/// A schema whose origin template has been edited since the copy was taken.
///
/// The signal only: whether to follow the upstream edit is the workspace's call, since applying it could invalidate stored entities.
#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct UpstreamChange {
    pub workspace_id: Uuid,
    pub schema_id: Uuid,
    pub schema_name: String,
    /// The version of the schema currently in use here.
    pub version: i32,
    pub template_id: Uuid,
    pub(crate) template_title: String,
    /// When the template was last edited.
    pub(crate) changed_at: DateTime<Utc>,
    /// Whether a push notification has been sent for this schema's upstream change.
    pub pending_notification: bool,
    pub summary: MergeDiffSummary,
    /// Why following this revision is refused, when it is; accepting the upstream definition still works.
    pub blocked: Option<String>,
}

/// Counts the decisions in a computed origin merge plan.
#[derive(Clone, Default, Serialize, schemars::JsonSchema)]
pub struct MergeDiffSummary {
    pub total_fields: usize,
    pub auto_add: usize,
    pub(crate) auto_update: usize,
    pub keep_local: usize,
    pub conflict: usize,
    pub has_conflicts: bool,
}
