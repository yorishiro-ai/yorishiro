use crate::models::schema_schemas::metaschema::MetaSchemaDefinition;
use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct CreateTemplateRequest {
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    #[schemars(with = "serde_json::Value")]
    pub(crate) definition: MetaSchemaDefinition,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    pub(crate) locale: Option<String>,
    pub(crate) author: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct UpdateTemplateRequest {
    pub(crate) name: Option<String>,
    /// Null clears the description; omission preserves it.
    #[serde(default)]
    pub(crate) description: crate::dtos::common::NullableUpdate<String>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub(crate) definition: Option<MetaSchemaDefinition>,
    pub(crate) tags: Option<Vec<String>>,
    /// Null clears the locale; omission preserves it.
    #[serde(default)]
    pub(crate) locale: crate::dtos::common::NullableUpdate<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ForkTemplateRequest {
    pub(crate) name: String,
}

impl From<CreateTemplateRequest> for crate::models::template_templates::CreateTemplateInput {
    fn from(request: CreateTemplateRequest) -> Self {
        Self {
            name: request.name,
            description: request.description,
            definition: request.definition,
            tags: request.tags,
            locale: request.locale,
            author: request.author,
        }
    }
}

impl From<UpdateTemplateRequest> for crate::models::template_templates::UpdateTemplateInput {
    fn from(request: UpdateTemplateRequest) -> Self {
        Self {
            name: request.name,
            description: request.description,
            definition: request.definition,
            tags: request.tags,
            locale: request.locale,
        }
    }
}
