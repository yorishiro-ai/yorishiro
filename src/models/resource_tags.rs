//! Partial updates to the key-value tags attached to a resource.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::{OptionExt, YorishiroError};

pub(crate) const NAME: &str = "Name";

pub(crate) fn display_name(tags: &Value) -> Option<&str> {
    tags.get(NAME).and_then(Value::as_str)
}

pub(crate) fn apply_changes(
    tags: &mut Value,
    mut changes: BTreeMap<String, Option<String>>,
) -> Result<(), YorishiroError> {
    if let Some(Some(name)) = changes.get_mut(NAME) {
        *name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(YorishiroError::ValidationFailed {
                message: "display name must contain 1 to 100 characters, or be null".into(),
                details: vec![],
                hint: "provide a shorter display name or null to clear it".into(),
            });
        }
    }
    let tags = tags.as_object_mut().or_internal("invalid resource tags")?;
    for (key, value) in changes {
        if let Some(value) = value {
            tags.insert(key, value.into());
        } else {
            tags.remove(&key);
        }
    }
    Ok(())
}
