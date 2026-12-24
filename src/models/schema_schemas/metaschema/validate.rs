//! Checks that a metaschema definition is internally consistent, with a bounded nesting depth.

use crate::error::{ValidationDetail, ValidationErrorCode, YorishiroError};

use super::types::{ArrayItemType, FieldDef, FieldTypeName, MetaSchemaDefinition};

/// Maximum nesting depth for object-type fields, which bounds recursion on adversarial definitions.
#[doc(hidden)]
pub const MAX_OBJECT_DEPTH: usize = 5;

/// Bounds on what one definition may ask the validator to hold, so a single schema cannot make every write compile and run an unbounded one.
const MAX_ENTITY_TYPES: usize = 64;
const MAX_FIELDS_PER_TYPE: usize = 256;
const MAX_PATTERN_LENGTH: usize = 1024;
const MAX_ENUM_VALUES: usize = 256;

/// A default search filter must be a non-empty object whose top-level keys name fields of the entity type.
fn validate_search_default_filter(
    type_name: &str,
    entity_type: &super::types::EntityTypeDef,
    details: &mut Vec<ValidationDetail>,
) {
    let Some(filter) = &entity_type.search_default_filter else {
        return;
    };
    let path = format!(
        "/entity_types{}/x-search-default-filter",
        jsonschema::paths::Location::new().join(type_name)
    );
    let Some(object) = filter.as_object().filter(|object| !object.is_empty()) else {
        details.push(ValidationDetail {
            field: path,
            problem: "x-search-default-filter must be a non-empty JSON object".into(),
            code: ValidationErrorCode::TypeMismatch,
            expected: Some("object".into()),
            actual: Some(filter.to_string()),
        });
        return;
    };
    for key in object.keys() {
        if !entity_type.fields.contains_key(key) {
            details.push(ValidationDetail {
                field: format!("{path}/{key}"),
                problem: format!("'{key}' is not a field of entity type '{type_name}'"),
                code: ValidationErrorCode::Other,
                expected: Some("a declared field".into()),
                actual: Some(key.clone()),
            });
        }
    }
}

/// Validates the metaschema definition itself:
/// - `entity_types` / `relation_types` must have minimal internal consistency
/// - `relation_types`' source/target must reference keys existing in this definition's `entity_types`
/// - array-type fields only allow items.type == "string" or "object" (with properties for the latter)
/// - object-type fields require non-empty properties, nested up to `MAX_OBJECT_DEPTH` levels
/// - format is only valid for string fields; minimum/maximum are only valid for number/integer fields and require minimum <= maximum
pub fn validate_definition(def: &MetaSchemaDefinition) -> Result<(), YorishiroError> {
    let mut details = Vec::new();

    if def.name.trim().is_empty() {
        details.push(ValidationDetail {
            field: "/name".into(),
            problem: "name must not be empty".into(),
            code: ValidationErrorCode::EmptyRequired,
            expected: None,
            actual: None,
        });
    }

    if def.entity_types.is_empty() {
        details.push(ValidationDetail {
            field: "/entity_types".into(),
            problem: "at least one entity type is required".into(),
            code: ValidationErrorCode::EmptyRequired,
            expected: Some("1+".into()),
            actual: Some("0".into()),
        });
    }

    if def.entity_types.len() > MAX_ENTITY_TYPES {
        details.push(limit_detail(
            "/entity_types",
            format!("at most {MAX_ENTITY_TYPES} entity types are allowed"),
            def.entity_types.len(),
        ));
    }
    for (type_name, entity_type) in &def.entity_types {
        if entity_type.fields.len() > MAX_FIELDS_PER_TYPE {
            details.push(limit_detail(
                &format!(
                    "/entity_types{}/fields",
                    jsonschema::paths::Location::new().join(type_name.as_str())
                ),
                format!("at most {MAX_FIELDS_PER_TYPE} fields are allowed per entity type"),
                entity_type.fields.len(),
            ));
        }
        let fields_path = format!(
            "/entity_types{}/fields",
            jsonschema::paths::Location::new().join(type_name.as_str()),
        );
        validate_fields(&entity_type.fields, &fields_path, 1, &mut details);
        validate_search_default_filter(type_name, entity_type, &mut details);
    }

    for (relation_name, relation) in &def.relation_types {
        let relation_path = format!(
            "/relation_types{}",
            jsonschema::paths::Location::new().join(relation_name.as_str())
        );

        if !def.entity_types.contains_key(&relation.source) {
            details.push(ValidationDetail {
                field: format!("{relation_path}/source"),
                problem: format!(
                    "source entity type '{}' is not defined in entity_types",
                    relation.source
                ),
                code: ValidationErrorCode::UndefinedEntityType,
                expected: Some("defined in entity_types".into()),
                actual: Some(relation.source.clone()),
            });
        }

        if !def.entity_types.contains_key(&relation.target) {
            details.push(ValidationDetail {
                field: format!("{relation_path}/target"),
                problem: format!(
                    "target entity type '{}' is not defined in entity_types",
                    relation.target
                ),
                code: ValidationErrorCode::UndefinedEntityType,
                expected: Some("defined in entity_types".into()),
                actual: Some(relation.target.clone()),
            });
        }
    }

    if details.is_empty() {
        Ok(())
    } else {
        Err(YorishiroError::ValidationFailed {
            message: format!("metaschema definition '{}' is invalid", def.name),
            details,
            hint: "Check the consistency between entity_types and relation_types".into(),
        })
    }
}

fn validate_fields(
    fields: &std::collections::BTreeMap<String, FieldDef>,
    path: &str,
    depth: usize,
    details: &mut Vec<ValidationDetail>,
) {
    for (name, field) in fields {
        let field_path = format!(
            "{path}{}",
            jsonschema::paths::Location::new().join(name.as_str())
        );
        if let Some(rule) = &field.required_when
            && (&rule.field == name
                || !fields.get(&rule.field).is_some_and(|source| {
                    source.r#type == FieldTypeName::String
                        && source
                            .enum_values
                            .as_ref()
                            .is_none_or(|values| values.contains(&rule.equals))
                }))
        {
            details.push(ValidationDetail {
                field: format!("{field_path}/required_when"),
                problem: "the condition must match an allowed value of another string field in the same object".into(),
                code: ValidationErrorCode::Other,
                expected: None,
                actual: None,
            });
        }
        validate_field(field, &field_path, depth, details);
    }
}

fn validate_field(
    field: &FieldDef,
    field_path: &str,
    depth: usize,
    details: &mut Vec<ValidationDetail>,
) {
    validate_nested_fields(field, field_path, depth, details);
    validate_scalar_constraints(field, field_path, details);
    validate_string_and_array_constraints(field, field_path, details);
}

fn validate_nested_fields(
    field: &FieldDef,
    field_path: &str,
    depth: usize,
    details: &mut Vec<ValidationDetail>,
) {
    if field.r#type == FieldTypeName::Array {
        match &field.items {
            Some(items) => match items.r#type {
                ArrayItemType::String => {}
                ArrayItemType::Object => match &items.properties {
                    Some(properties) if !properties.is_empty() => {
                        if depth >= MAX_OBJECT_DEPTH {
                            details.push(ValidationDetail {
                                field: format!("{field_path}/items/properties"),
                                problem: format!(
                                    "object nesting exceeds max depth of {MAX_OBJECT_DEPTH}"
                                ),
                                code: ValidationErrorCode::DepthExceeded,
                                expected: Some(MAX_OBJECT_DEPTH.to_string()),
                                actual: Some(depth.to_string()),
                            });
                        } else {
                            validate_fields(
                                properties,
                                &format!("{field_path}/items/properties"),
                                depth + 1,
                                details,
                            );
                        }
                    }
                    _ => details.push(ValidationDetail {
                        field: format!("{field_path}/items/properties"),
                        problem: "array items.type = 'object' requires non-empty properties".into(),
                        code: ValidationErrorCode::EmptyObjectProperties,
                        expected: Some("non-empty properties".into()),
                        actual: None,
                    }),
                },
            },
            None => details.push(ValidationDetail {
                field: format!("{field_path}/items"),
                problem: "array field requires items.type = 'string' or 'object'".into(),
                code: ValidationErrorCode::EmptyRequired,
                expected: Some("items.type".into()),
                actual: None,
            }),
        }
    }

    if field.r#type == FieldTypeName::Object {
        match &field.properties {
            Some(properties) if !properties.is_empty() => {
                if depth >= MAX_OBJECT_DEPTH {
                    details.push(ValidationDetail {
                        field: format!("{field_path}/properties"),
                        problem: format!("object nesting exceeds max depth of {MAX_OBJECT_DEPTH}"),
                        code: ValidationErrorCode::DepthExceeded,
                        expected: Some(MAX_OBJECT_DEPTH.to_string()),
                        actual: Some(depth.to_string()),
                    });
                } else {
                    validate_fields(
                        properties,
                        &format!("{field_path}/properties"),
                        depth + 1,
                        details,
                    );
                }
            }
            _ => details.push(ValidationDetail {
                field: field_path.to_string(),
                problem: "object field requires non-empty properties".into(),
                code: ValidationErrorCode::EmptyObjectProperties,
                expected: Some("non-empty properties".into()),
                actual: None,
            }),
        }
    }
}

fn limit_detail(field: &str, problem: String, actual: usize) -> ValidationDetail {
    ValidationDetail {
        field: field.to_string(),
        problem,
        code: ValidationErrorCode::Other,
        expected: None,
        actual: Some(actual.to_string()),
    }
}

fn validate_scalar_constraints(
    field: &FieldDef,
    field_path: &str,
    details: &mut Vec<ValidationDetail>,
) {
    if let Some(format) = &field.format {
        if field.r#type != FieldTypeName::String {
            details.push(ValidationDetail {
                field: format!("{field_path}/format"),
                problem: format!(
                    "format is only valid for string fields, but field type is {:?}",
                    field.r#type
                ),
                code: ValidationErrorCode::TypeMismatch,
                expected: Some("string".into()),
                actual: Some(format!("{:?}", field.r#type)),
            });
        } else if !matches!(
            format.as_str(),
            "date" | "date-time" | "uri" | "email" | "uuid"
        ) {
            details.push(ValidationDetail {
                field: format!("{field_path}/format"),
                problem: format!(
                    "unsupported string format '{format}' (expected date / date-time / uri / email / uuid)"
                ),
                code: ValidationErrorCode::UnsupportedFormat,
                expected: Some("date / date-time / uri / email / uuid".into()),
                actual: Some(format.clone()),
            });
        }
    }

    if let Some(values) = &field.enum_values {
        // The projection emits the strings as they are, so on any other type no value could ever match.
        if field.r#type != FieldTypeName::String {
            details.push(ValidationDetail {
                field: format!("{field_path}/enum"),
                problem: format!(
                    "enum is only valid for string fields, but field type is {:?}",
                    field.r#type
                ),
                code: ValidationErrorCode::TypeMismatch,
                expected: Some("string".into()),
                actual: Some(format!("{:?}", field.r#type)),
            });
        } else if values.is_empty() || values.len() > MAX_ENUM_VALUES {
            details.push(limit_detail(
                &format!("{field_path}/enum"),
                format!("enum needs between 1 and {MAX_ENUM_VALUES} values"),
                values.len(),
            ));
        }
    }

    let numeric_type = matches!(field.r#type, FieldTypeName::Number | FieldTypeName::Integer);
    if !numeric_type && (field.minimum.is_some() || field.maximum.is_some()) {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!(
                "minimum/maximum are only valid for number/integer fields, but field type is {:?}",
                field.r#type
            ),
            code: ValidationErrorCode::NumericOnNonNumeric,
            expected: Some("number or integer".into()),
            actual: Some(format!("{:?}", field.r#type)),
        });
    }
    if let (Some(minimum), Some(maximum)) = (field.minimum, field.maximum)
        && minimum > maximum
    {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!("minimum ({minimum}) must not exceed maximum ({maximum})"),
            code: ValidationErrorCode::MinExceedsMax,
            expected: format!("<= {maximum}").into(),
            actual: Some(minimum.to_string()),
        });
    }
}

fn validate_string_and_array_constraints(
    field: &FieldDef,
    field_path: &str,
    details: &mut Vec<ValidationDetail>,
) {
    let string_type = field.r#type == FieldTypeName::String;
    if !string_type
        && (field.min_length.is_some() || field.max_length.is_some() || field.pattern.is_some())
    {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!(
                "minLength/maxLength/pattern are only valid for string fields, but field type is {:?}",
                field.r#type
            ),
            code: ValidationErrorCode::StringConstraintOnNonString,
            expected: Some("string".into()),
            actual: Some(format!("{:?}", field.r#type)),
        });
    }
    if let (Some(min), Some(max)) = (field.min_length, field.max_length)
        && min > max
    {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!("minLength ({min}) must not exceed maxLength ({max})"),
            code: ValidationErrorCode::MinExceedsMax,
            expected: format!("<= {max}").into(),
            actual: Some(min.to_string()),
        });
    }
    if let Some(pattern) = &field.pattern
        && pattern.len() > MAX_PATTERN_LENGTH
    {
        details.push(limit_detail(
            &format!("{field_path}/pattern"),
            format!("a pattern may be at most {MAX_PATTERN_LENGTH} bytes"),
            pattern.len(),
        ));
    } else if let Some(pattern) = &field.pattern
        && jsonschema::validator_for(&serde_json::json!({ "pattern": pattern })).is_err()
    {
        details.push(ValidationDetail {
            field: format!("{field_path}/pattern"),
            problem: format!("invalid regular expression: '{pattern}'"),
            code: ValidationErrorCode::InvalidPattern,
            expected: Some("valid regex".into()),
            actual: Some(pattern.clone()),
        });
    }

    let array_type = field.r#type == FieldTypeName::Array;
    if !array_type && (field.min_items.is_some() || field.max_items.is_some() || field.unique_items)
    {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!(
                "minItems/maxItems/uniqueItems are only valid for array fields, but field type is {:?}",
                field.r#type
            ),
            code: ValidationErrorCode::ArrayConstraintOnNonArray,
            expected: Some("array".into()),
            actual: Some(format!("{:?}", field.r#type)),
        });
    }
    if let (Some(min), Some(max)) = (field.min_items, field.max_items)
        && min > max
    {
        details.push(ValidationDetail {
            field: field_path.to_string(),
            problem: format!("minItems ({min}) must not exceed maxItems ({max})"),
            code: ValidationErrorCode::MinExceedsMax,
            expected: format!("<= {max}").into(),
            actual: Some(min.to_string()),
        });
    }
}
