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

fn field_to_json_schema(field: &FieldDef) -> Value {
    let mut schema = Map::new();

    schema.insert(
        "type".into(),
        Value::String(field.r#type.as_db_str().into()),
    );

    if let Some(description) = &field.description {
        schema.insert("description".into(), Value::String(description.clone()));
    }
    if let Some(enum_values) = &field.enum_values {
        schema.insert(
            "enum".into(),
            Value::Array(enum_values.iter().cloned().map(Value::String).collect()),
        );
    }
    if let Some(format) = &field.format {
        schema.insert("format".into(), Value::String(format.clone()));
    }
    if let Some(minimum) = field.minimum {
        schema.insert("minimum".into(), json!(minimum));
    }
    if let Some(maximum) = field.maximum {
        schema.insert("maximum".into(), json!(maximum));
    }
    if let Some(min_length) = field.min_length {
        schema.insert("minLength".into(), json!(min_length));
    }
    if let Some(max_length) = field.max_length {
        schema.insert("maxLength".into(), json!(max_length));
    }
    if let Some(pattern) = &field.pattern {
        schema.insert("pattern".into(), Value::String(pattern.clone()));
    }
    if let Some(min_items) = field.min_items {
        schema.insert("minItems".into(), json!(min_items));
    }
    if let Some(max_items) = field.max_items {
        schema.insert("maxItems".into(), json!(max_items));
    }
    if field.unique_items {
        schema.insert("uniqueItems".into(), json!(true));
    }
    if let Some(default) = &field.default {
        schema.insert("default".into(), default.clone());
    }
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
