//! Projects an entity type definition onto the JSON Schema used for validating entity data and for MCP input schemas.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use super::types::{EntityTypeDef, FieldDef, FieldTypeName};

#[must_use]
pub fn entity_type_to_json_schema(entity_type: &EntityTypeDef) -> Value {
    Value::Object(properties_to_json_schema(&entity_type.fields))
}

fn properties_to_json_schema(fields: &BTreeMap<String, FieldDef>) -> Map<String, Value> {
    let mut properties = Map::new();
    let mut required = Vec::new();
    let mut conditions = Vec::new();

    for (field_name, field) in fields {
        properties.insert(field_name.clone(), field_to_json_schema(field));
        if field.required {
            required.push(Value::String(field_name.clone()));
        } else if let Some(rule) = &field.required_when {
            conditions.push(json!({
                "if": {
                    "required": [&rule.field],
                    "properties": { (&rule.field): { "const": &rule.equals } }
                },
                "then": { "required": [field_name] }
            }));
        }
    }

    let mut schema = Map::from_iter([
        ("type".into(), json!("object")),
        ("properties".into(), Value::Object(properties)),
        ("additionalProperties".into(), Value::Bool(false)),
    ]);

    if !required.is_empty() {
        schema.insert("required".into(), Value::Array(required));
    }
    if !conditions.is_empty() {
        schema.insert("allOf".into(), Value::Array(conditions));
    }

    schema
}

/// The keywords of [`FieldDef`] that are copied as they are; `items` and `properties` are projected below.
const COPIED_KEYWORDS: &[&str] = &[
    "type",
    "description",
    "enum",
    "format",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "pattern",
    "minItems",
    "maxItems",
    "uniqueItems",
    "default",
];

fn field_to_json_schema(field: &FieldDef) -> Value {
    let Value::Object(mut schema) = json!(field) else {
        unreachable!("a struct serializes to a JSON object");
    };
    schema.retain(|keyword, _| COPIED_KEYWORDS.contains(&keyword.as_str()));

    if matches!(field.r#type, FieldTypeName::Array)
        && let Some(items) = &field.items
    {
        let items_schema = if items.r#type == super::types::ArrayItemType::Object {
            Value::Object(properties_to_json_schema(
                items.properties.as_ref().unwrap_or(&BTreeMap::new()),
            ))
        } else {
            json!({ "type": items.r#type.to_string() })
        };
        schema.insert("items".into(), items_schema);
    }

    if matches!(field.r#type, FieldTypeName::Object)
        && let Some(properties) = &field.properties
    {
        schema.extend(properties_to_json_schema(properties));
    }

    Value::Object(schema)
}
