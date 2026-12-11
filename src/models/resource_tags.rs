//! The key-value tags attached to a resource, and the rules every writer applies to them.
//!
//! Tags are free-form except for `Name`, which is the resource's display name, and the `yrn:` key prefix, which Yorishiro reserves.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::error::{OptionExt, YorishiroError};

pub(crate) const NAME: &str = "Name";

const MAX_TAGS: usize = 50;
const MAX_KEY_CHARS: usize = 128;
const MAX_VALUE_CHARS: usize = 256;
const RESERVED_PREFIX: &str = "yrn:";
const CHARSET: &str = "letters, digits, spaces and _ . : / = + - @";

/// How a resource type compares tag keys.
/// IAM users compare them ignoring case, as AWS does, so writing `department` replaces `Department`.
#[derive(Clone, Copy)]
pub(crate) enum Keys {
    Exact,
    IgnoreCase,
}

pub(crate) fn display_name(tags: &Value) -> Option<&str> {
    tags.get(NAME).and_then(Value::as_str)
}

/// Applies a partial update: a value sets a key, `None` removes it, and omitted keys stay as they are.
pub(crate) fn apply_changes(
    tags: &mut Value,
    changes: BTreeMap<String, Option<String>>,
    keys: Keys,
) -> Result<(), YorishiroError> {
    let mut next: Map<String, Value> = tags
        .as_object()
        .or_internal("invalid resource tags")?
        .clone();
    if matches!(keys, Keys::IgnoreCase) {
        let mut seen = std::collections::BTreeSet::new();
        for key in changes.keys() {
            if !seen.insert(key.to_lowercase()) {
                return Err(invalid(
                    format!("tag key '{key}' is given twice, differing only in case"),
                    "send each key once",
                ));
            }
        }
    }
    for (key, value) in changes {
        validate_key(&key)?;
        if let Some(value) = &value {
            validate_value(&key, value)?;
        }
        let existing = next
            .keys()
            .find(|current| match keys {
                Keys::Exact => **current == key,
                Keys::IgnoreCase => current.to_lowercase() == key.to_lowercase(),
            })
            .cloned();
        if let Some(existing) = existing {
            next.remove(&existing);
        }
        if let Some(value) = value {
            next.insert(key, Value::String(value));
        }
    }
    if next.len() > MAX_TAGS {
        return Err(invalid(
            format!("a resource can have at most {MAX_TAGS} tags"),
            "remove a tag first, or send null for a key to delete it",
        ));
    }
    *tags = Value::Object(next);
    Ok(())
}

/// The tags of a new resource, checked by the same rules as an update.
pub(crate) fn from_map(
    tags: BTreeMap<String, String>,
    keys: Keys,
) -> Result<Value, YorishiroError> {
    let mut value = Value::Object(Map::new());
    apply_changes(
        &mut value,
        tags.into_iter()
            .map(|(key, tag)| (key, Some(tag)))
            .collect(),
        keys,
    )?;
    Ok(value)
}

fn invalid(message: String, hint: &str) -> YorishiroError {
    YorishiroError::ValidationFailed {
        message,
        details: vec![],
        hint: hint.into(),
    }
}

fn allowed(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, ' ' | '_' | '.' | ':' | '/' | '=' | '+' | '-' | '@')
}

fn validate_key(key: &str) -> Result<(), YorishiroError> {
    let length = key.chars().count();
    if length == 0 || length > MAX_KEY_CHARS || !key.chars().all(allowed) {
        return Err(invalid(
            format!("a tag key must contain 1 to {MAX_KEY_CHARS} characters: {CHARSET}"),
            "shorten the key or remove the other characters",
        ));
    }
    if key
        .get(..RESERVED_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_PREFIX))
    {
        return Err(invalid(
            format!("tag keys starting with '{RESERVED_PREFIX}' are reserved"),
            "choose another key",
        ));
    }
    Ok(())
}

fn validate_value(key: &str, value: &str) -> Result<(), YorishiroError> {
    if value.chars().count() > MAX_VALUE_CHARS || !value.chars().all(allowed) {
        return Err(invalid(
            format!(
                "the value of tag '{key}' must contain 0 to {MAX_VALUE_CHARS} characters: {CHARSET}"
            ),
            "shorten the value or remove the other characters",
        ));
    }
    Ok(())
}
