use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::Value;

use crate::error::{ResultExt, ValidationDetail, ValidationErrorCode, YorishiroError};
use crate::models::schema_schemas::metaschema;

/// Represents where a validation error occurred as a JSON Pointer.
/// For `required` violations, `instance_path()` alone only points at the containing object and doesn't say which property is missing, so the missing property name is appended.
fn error_field_pointer(err: &jsonschema::ValidationError<'_>) -> String {
    let base = err.instance_path().to_string();
    if let jsonschema::error::ValidationErrorKind::Required { property } = err.kind()
        && let Some(name) = property.as_str()
    {
        err.instance_path().join(name).to_string()
    } else {
        base
    }
}

const VALIDATOR_CACHE_LIMIT: usize = 256;

/// Compiled validators by the definition they came from, so a write does not recompile every pattern and enum.
/// shortcut: the cache is cleared whole at the limit; switch to an LRU if a workload cycles through more definitions.
static VALIDATORS: LazyLock<Mutex<HashMap<String, Arc<jsonschema::Validator>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn validator_for(
    entity_type_def: &metaschema::EntityTypeDef,
) -> Result<Arc<jsonschema::Validator>, YorishiroError> {
    let key = serde_json::to_string(entity_type_def).internal()?;
    let cached = VALIDATORS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(validator) = cached {
        return Ok(validator);
    }
    let schema = metaschema::entity_type_to_json_schema(entity_type_def);
    let validator = Arc::new(
        jsonschema::options()
            .should_validate_formats(true)
            .build(&schema)
            .internal()?,
    );
    let mut cache = VALIDATORS.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.len() >= VALIDATOR_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, Arc::clone(&validator));
    drop(cache);
    Ok(validator)
}

/// Validates `data` against the JSON Schema generated from the `entity_type` definition.
///
/// Reuses `entity_type_to_json_schema`'s schema as-is so validation logic isn't duplicated between entities and the MCP inputSchema.
pub fn validate_data(
    entity_type_def: &metaschema::EntityTypeDef,
    data: &Value,
) -> Result<(), YorishiroError> {
    let validator = validator_for(entity_type_def)?;

    let details: Vec<ValidationDetail> = validator
        .iter_errors(data)
        .map(|err| ValidationDetail {
            field: error_field_pointer(&err),
            problem: err.to_string(),
            code: ValidationErrorCode::Other,
            expected: None,
            actual: None,
        })
        .collect();

    if details.is_empty() {
        Ok(())
    } else {
        Err(YorishiroError::ValidationFailed {
            message: "entity data does not conform to its schema".into(),
            details,
            hint: "Check the entity_type field definitions against the submitted data".into(),
        })
    }
}

/// Validates `data` that may carry top-level keys the definition no longer declares, as long as `stored` already had them.
///
/// A write that only rewrites data a workspace already holds (an update, a restore, an import) must not fail on keys the client did not introduce.
/// Only top-level keys are tolerated; nested undeclared keys are still rejected.
pub fn validate_stored_data(
    entity_type_def: &metaschema::EntityTypeDef,
    data: &Value,
    stored: &Value,
) -> Result<(), YorishiroError> {
    let (Value::Object(object), Value::Object(stored)) = (data, stored) else {
        return validate_data(entity_type_def, data);
    };
    let kept = |key: &String| entity_type_def.fields.contains_key(key) || !stored.contains_key(key);
    if object.keys().all(kept) {
        return validate_data(entity_type_def, data);
    }
    let declared: serde_json::Map<String, Value> = object
        .iter()
        .filter(|(key, _)| kept(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    validate_data(entity_type_def, &Value::Object(declared))
}

pub(crate) fn resolve_entity_type<'a>(
    definition: &'a metaschema::MetaSchemaDefinition,
    entity_type: &str,
) -> Result<&'a metaschema::EntityTypeDef, YorishiroError> {
    definition.entity_types.get(entity_type).ok_or_else(|| {
        YorishiroError::not_found(format!(
            "entity_type '{entity_type}' is not defined in schema '{}'",
            definition.name
        ))
    })
}
