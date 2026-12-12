use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditForkRequest {
    pub(crate) definition: MetaSchemaDefinition,
    pub(crate) expected_fork_schema_version: Option<i32>,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FollowForkRequest {
    /// Allow discarding local fork edits.
    #[serde(default)]
    pub(crate) force: bool,
    pub(crate) expected_fork_schema_version: Option<i32>,
    pub(crate) expected_source_schema_version: Option<i32>,
}
