//! Display-name and `replace_max_*` request fields, folded into their current form.
//!
//! Each field is hidden from the `OpenAPI` and MCP schemas, and a request that sends one logs a warning.

use std::collections::BTreeMap;

use crate::dtos::common::NullableUpdate;

fn warn(field: &str) {
    tracing::warn!(
        field,
        "deprecated request field; it will be rejected in a later release"
    );
}

/// Moves a legacy name into the `Name` tag of a create request, unless the request already sets `Name`.
pub(crate) fn name_into_tags(
    tags: &mut BTreeMap<String, String>,
    field: &str,
    value: Option<String>,
) {
    let Some(value) = value else { return };
    warn(field);
    tags.entry("Name".to_owned()).or_insert(value);
}

/// Moves a legacy name into the `Name` tag change of an update request, unless the request already changes `Name`.
pub(crate) fn name_change_into_tags(
    tags: &mut BTreeMap<String, Option<String>>,
    field: &str,
    value: Option<String>,
) {
    let Some(value) = value else { return };
    warn(field);
    tags.entry("Name".to_owned()).or_insert(Some(value));
}

/// Reads a legacy `replace_max_*` flag.
/// `false` kept the cap whatever `max_*` held; `true` replaced it, and a missing value cleared it.
pub(crate) fn replace_flag<T>(field: &str, replace: Option<bool>, max: &mut NullableUpdate<T>) {
    let Some(replace) = replace else { return };
    warn(field);
    if !replace {
        *max = NullableUpdate::Keep;
    } else if max.is_keep() {
        *max = NullableUpdate::Replace(None);
    }
}
