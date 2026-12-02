use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::FieldDef;

/// Projects the marked fields, retaining the enclosing object and array structure.
pub(crate) fn embedding_fields(
    fields: &BTreeMap<String, FieldDef>,
    data: &Value,
) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|(name, field)| {
            let value = project_field(field, data.get(name)?)?;
            Some((name.clone(), value))
        })
        .collect()
}

fn project_field(field: &FieldDef, value: &Value) -> Option<Value> {
    if field.x_embed {
        return Some(value.clone());
    }
    match value {
        Value::Object(_) => project_object(field.properties.as_ref()?, value),
        Value::Array(items) => {
            let fields = field.items.as_ref()?.properties.as_ref()?;
            let projected: Vec<_> = items
                .iter()
                .map(|item| project_object(fields, item))
                .collect();
            projected.iter().any(Option::is_some).then(|| {
                Value::Array(
                    projected
                        .into_iter()
                        .map(Option::unwrap_or_default)
                        .collect(),
                )
            })
        }
        _ => None,
    }
}

fn project_object(fields: &BTreeMap<String, FieldDef>, value: &Value) -> Option<Value> {
    let projected = embedding_fields(fields, value);
    (!projected.is_empty()).then_some(Value::Object(projected))
}
