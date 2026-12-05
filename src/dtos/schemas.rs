use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::YorishiroError;
use crate::models::schema_schemas::SchemaRecord;
use crate::models::schema_schemas::metaschema::{MetaSchemaDefinition, VersioningDiff};

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct CreateSchemaResponse {
    pub(crate) schema: SchemaRecord,
    pub(crate) diff: VersioningDiff,
}

/// Either an inline schema definition, or a reference to a template.
///
/// `template_id` is either a built-in id (`"task-management"`, see `GET /api/templates`) or a UUID from the tenant's template library (`GET /api/template-library`).
///
/// The inline form uses a flat `MetaSchemaDefinition` body.
#[derive(Deserialize, schemars::JsonSchema)]
#[schemars(with = "CreateSchemaSource")]
pub(crate) struct CreateSchemaRequest {
    template_id: Option<String>,
    #[serde(flatten)]
    definition: Map<String, Value>,
}

impl TryFrom<CreateSchemaRequest> for CreateSchemaSource {
    type Error = YorishiroError;

    fn try_from(request: CreateSchemaRequest) -> Result<Self, Self::Error> {
        let has_definition = if request.template_id.is_none() {
            !request.definition.is_empty()
        } else {
            ["name", "description", "entity_types", "relation_types"]
                .iter()
                .any(|field| request.definition.contains_key(*field))
        };
        let definition = has_definition.then_some(Value::Object(request.definition));
        Self::from_parts(definition, request.template_id)
    }
}

#[derive(schemars::JsonSchema)]
#[serde(untagged)]
pub(crate) enum CreateSchemaSource {
    Definition(MetaSchemaDefinition),
    Template { template_id: String },
}

impl CreateSchemaSource {
    pub(crate) fn from_parts(
        definition: Option<Value>,
        template_id: Option<String>,
    ) -> Result<Self, YorishiroError> {
        let message = match (definition, template_id) {
            (Some(_), Some(_)) => "definition and template_id are mutually exclusive",
            (None, None) => "one of definition or template_id is required",
            (Some(definition), None) => {
                return serde_json::from_value(definition)
                    .map(Self::Definition)
                    .map_err(|err| YorishiroError::ValidationFailed {
                        message: format!("invalid schema definition: {err}"),
                        details: vec![],
                        hint: "Check the structure of MetaSchemaDefinition (name/description/entity_types/relation_types)".into(),
                    });
            }
            (None, Some(template_id)) => return Ok(Self::Template { template_id }),
        };
        Err(YorishiroError::ValidationFailed {
            message: message.into(),
            details: vec![],
            hint: "Set exactly one of `definition` or `template_id`".into(),
        })
    }
}
