use std::collections::BTreeMap;

use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;
use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CreateTemplateRequest {
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    #[schemars(with = "serde_json::Value")]
    pub(crate) definition: MetaSchemaDefinition,
    #[serde(default)]
    pub(crate) categories: Vec<String>,
    pub(crate) listing_description: Option<String>,
    #[serde(default)]
    pub(crate) listing_tags: Vec<String>,
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, String>,
    pub(crate) locale: Option<String>,
    pub(crate) author: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ForkTemplateRequest {
    pub(crate) title: String,
}
