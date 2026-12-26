use serde::{Deserialize, Serialize};

use crate::edition::ee::models::schema_schemas::MergeDiffSummary;
use crate::models::schema_schemas::SchemaRecord;
use crate::models::schema_schemas::metaschema::VersioningDiff;

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct MergeResponse {
    pub(crate) schema: SchemaRecord,
    pub(crate) diff: VersioningDiff,
    pub(crate) summary: MergeDiffSummary,
}

/// How applying a merge follows the origin template.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MergeStrategy {
    /// Three-way merge; refuses conflicts and relation-type changes.
    #[default]
    Merge,
    /// Write the template's definition as the next version, discarding local changes.
    AcceptUpstream,
}

/// Query parameters of the merge apply.
#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct MergeParams {
    #[serde(default)]
    pub(crate) strategy: MergeStrategy,
}
