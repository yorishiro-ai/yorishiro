use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::error::YorishiroError;
use crate::models::schema_schemas::SchemaRecord;
use crate::models::schema_schemas::metaschema::{MetaSchemaDefinition, VersioningDiff};

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct SchemaVersionPath {
    pub(crate) schema_id: Uuid,
    pub(crate) version: i32,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateSchemaRequest {
    /// Tags to set. A null value removes the key.
    pub(crate) resource_tags: BTreeMap<String, Option<String>>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub(crate) struct CreateSchemaResponse {
    pub(crate) schema: SchemaRecord,
    pub(crate) diff: VersioningDiff,
}

/// Either an inline schema definition, or a reference to a template.
///
/// `template_id` is the UUID of a template in the tenant's library (`GET /api/template-library`); fork a marketplace template into the library first.
///
/// The inline form uses a flat `MetaSchemaDefinition` body.
#[derive(Deserialize, schemars::JsonSchema)]
#[schemars(with = "CreateSchemaSource")]
pub(crate) struct CreateSchemaRequest {
    template_id: Option<Uuid>,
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
    Template { template_id: Uuid },
}

impl CreateSchemaSource {
    pub(crate) fn from_parts(
        definition: Option<Value>,
        template_id: Option<Uuid>,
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
