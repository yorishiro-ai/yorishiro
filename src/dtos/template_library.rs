use std::collections::BTreeMap;

use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;
use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CreateTemplateRequest {
    #[serde(alias = "name")]
    pub(crate) title: String,
    pub(crate) description: Option<String>,
    #[schemars(with = "serde_json::Value")]
    pub(crate) definition: MetaSchemaDefinition,
    #[serde(default, alias = "tags")]
    pub(crate) categories: Vec<String>,
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, String>,
    pub(crate) locale: Option<String>,
    pub(crate) author: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct UpdateTemplateRequest {
    #[serde(alias = "name")]
    pub(crate) title: Option<String>,
    /// Null clears the description; omission preserves it.
    #[serde(default)]
    pub(crate) description: crate::dtos::common::NullableUpdate<String>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub(crate) definition: Option<MetaSchemaDefinition>,
    #[serde(alias = "tags")]
    pub(crate) categories: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) resource_tags: BTreeMap<String, Option<String>>,
    /// Null clears the locale; omission preserves it.
    #[serde(default)]
    pub(crate) locale: crate::dtos::common::NullableUpdate<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ForkTemplateRequest {
    pub(crate) title: String,
}

impl From<CreateTemplateRequest> for crate::models::template_templates::CreateTemplateInput {
    fn from(request: CreateTemplateRequest) -> Self {
        Self {
            title: request.title,
            description: request.description,
            definition: request.definition,
            categories: request.categories,
            resource_tags: request.resource_tags,
            locale: request.locale,
            author: request.author,
        }
    }
}

impl From<UpdateTemplateRequest> for crate::models::template_templates::UpdateTemplateInput {
    fn from(request: UpdateTemplateRequest) -> Self {
        Self {
            title: request.title,
            description: request.description,
            definition: request.definition,
            categories: request.categories,
            resource_tags: request.resource_tags,
            locale: request.locale,
        }
    }
}
