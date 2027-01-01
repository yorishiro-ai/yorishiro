//! Compares two metaschema definitions and reports whether the change is backward compatible.

use std::collections::BTreeMap;

use serde::Serialize;

use super::types::{FieldDef, MetaSchemaDefinition};

/// Whether a schema change is backward compatible, and if not, why.
#[derive(Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct VersioningDiff {
    pub is_breaking: bool,
    pub reasons: Vec<String>,
}

/// Non-breaking: adding an optional field, description changes, adding enum values.
///
/// Breaking: removing/renaming a field, changing its type, making it required, removing an `entity_type`, changing a `relation_type`.
#[must_use]
pub fn diff(old: &MetaSchemaDefinition, new: &MetaSchemaDefinition) -> VersioningDiff {
    let mut reasons = Vec::new();

    for (type_name, old_entity_type) in &old.entity_types {
        let Some(new_entity_type) = new.entity_types.get(type_name) else {
            reasons.push(format!("entity_type '{type_name}' was removed"));
            continue;
        };

        diff_fields(
            type_name,
            &old_entity_type.fields,
            &new_entity_type.fields,
            &mut reasons,
        );
    }

    for (relation_name, old_relation) in &old.relation_types {
        match new.relation_types.get(relation_name) {
            None => reasons.push(format!("relation_type '{relation_name}' was removed")),
            Some(new_relation) => {
                if old_relation.source != new_relation.source
                    || old_relation.target != new_relation.target
                {
                    reasons.push(format!(
                        "relation_type '{relation_name}' source/target changed"
                    ));
                }
            }
        }
    }

    VersioningDiff {
        is_breaking: !reasons.is_empty(),
        reasons,
    }
}

/// The fields whose `x-omitted-means` declaration `new` changes or removes, as paths.
/// A field that `new` no longer has is not listed.
pub(crate) fn redeclared_omissions(
    old: &MetaSchemaDefinition,
    new: &MetaSchemaDefinition,
) -> Vec<String> {
    let mut found = Vec::new();
    for (type_name, old_type) in &old.entity_types {
        if let Some(new_type) = new.entity_types.get(type_name) {
            omissions_in(type_name, &old_type.fields, &new_type.fields, &mut found);
        }
    }
    found
}

fn omissions_in(
    path: &str,
    old: &BTreeMap<String, FieldDef>,
    new: &BTreeMap<String, FieldDef>,
    found: &mut Vec<String>,
) {
    for (name, old_field) in old {
        let Some(new_field) = new.get(name) else {
            continue;
        };
        let path = format!("{path}.{name}");
        if old_field.x_omitted_means.is_some()
            && old_field.x_omitted_means != new_field.x_omitted_means
        {
            found.push(path.clone());
        }
        if let (Some(old), Some(new)) = (&old_field.properties, &new_field.properties) {
            omissions_in(&path, old, new, found);
        }
        if let (Some(old), Some(new)) = (&old_field.items, &new_field.items)
            && let (Some(old), Some(new)) = (&old.properties, &new.properties)
        {
            omissions_in(&format!("{path}[]"), old, new, found);
        }
    }
}

/// Whether an upper bound got stricter: a lower ceiling, or a ceiling where there was none.
///
/// Comparing the two `Option`s directly gets both directions backwards, because `None` sorts below every `Some`.
fn lowered_ceiling<T: PartialOrd>(old: Option<T>, new: Option<T>) -> bool {
    match (old, new) {
        (None, Some(_)) => true,
        (_, None) => false,
        (Some(old), Some(new)) => new < old,
    }
}

/// The floor-side mirror of [`lowered_ceiling`].
fn raised_floor<T: PartialOrd>(old: Option<T>, new: Option<T>) -> bool {
    match (old, new) {
        (None, Some(_)) => true,
        (_, None) => false,
        (Some(old), Some(new)) => new > old,
    }
}

/// Compares two field maps under a common `path` prefix and pushes the breaking-change reasons into `reasons`.
fn diff_fields(
    path: &str,
    old_fields: &BTreeMap<String, FieldDef>,
    new_fields: &BTreeMap<String, FieldDef>,
    reasons: &mut Vec<String>,
) {
    for (field_name, old_field) in old_fields {
        let Some(new_field) = new_fields.get(field_name) else {
            reasons.push(format!(
                "field '{field_name}' was removed from '{path}' (or renamed)"
            ));
            continue;
        };

        if old_field.r#type != new_field.r#type {
            reasons.push(format!(
                "field '{path}.{field_name}' changed type from {:?} to {:?}",
                old_field.r#type, new_field.r#type
            ));
        }

        if !old_field.required && new_field.required {
            reasons.push(format!("field '{path}.{field_name}' became required"));
        }
        if !old_field.required
            && !new_field.required
            && new_field.required_when.is_some()
            && old_field.required_when != new_field.required_when
        {
            reasons.push(format!(
                "field '{path}.{field_name}' has a new requirement condition"
            ));
        }

        if let (Some(old_items), Some(new_items)) = (&old_field.items, &new_field.items) {
            if old_items.r#type != new_items.r#type {
                reasons.push(format!(
                    "field '{path}.{field_name}' array items type changed from '{}' to '{}'",
                    old_items.r#type, new_items.r#type
                ));
            } else if old_items.r#type == super::types::ArrayItemType::Object {
                diff_fields(
                    &format!("{path}.{field_name}[]"),
                    old_items.properties.as_ref().unwrap_or(&BTreeMap::new()),
                    new_items.properties.as_ref().unwrap_or(&BTreeMap::new()),
                    reasons,
                );
            }
        }

        if let (Some(old_properties), Some(new_properties)) =
            (&old_field.properties, &new_field.properties)
        {
            diff_fields(
                &format!("{path}.{field_name}"),
                old_properties,
                new_properties,
                reasons,
            );
        }

        // Narrowing a constraint can invalidate data that was valid before.
        let fp = |attr: &str| format!("field '{path}.{field_name}' {attr}");
        diff_enum(old_field, new_field, fp, reasons);

        if old_field.format.is_none() && new_field.format.is_some() {
            reasons.push(fp("added a format constraint"));
        } else if old_field.format != new_field.format
            && old_field.format.is_some()
            && new_field.format.is_some()
        {
            reasons.push(fp("changed its format constraint"));
        }

        if raised_floor(old_field.minimum, new_field.minimum) {
            reasons.push(fp("raised its minimum"));
        }
        if lowered_ceiling(old_field.maximum, new_field.maximum) {
            reasons.push(fp("lowered its maximum"));
        }

        if raised_floor(old_field.min_length, new_field.min_length) {
            reasons.push(fp("raised its minLength"));
        }
        if lowered_ceiling(old_field.max_length, new_field.max_length) {
            reasons.push(fp("lowered its maxLength"));
        }

        if old_field.pattern.is_none() && new_field.pattern.is_some() {
            reasons.push(fp("added a pattern constraint"));
        } else if old_field.pattern != new_field.pattern
            && old_field.pattern.is_some()
            && new_field.pattern.is_some()
        {
            reasons.push(fp("changed its pattern constraint"));
        }

        if raised_floor(old_field.min_items, new_field.min_items) {
            reasons.push(fp("raised its minItems"));
        }
        if lowered_ceiling(old_field.max_items, new_field.max_items) {
            reasons.push(fp("lowered its maxItems"));
        }

        if !old_field.unique_items && new_field.unique_items {
            reasons.push(fp("added uniqueItems constraint"));
        }
    }

    for (field_name, new_field) in new_fields {
        if !old_fields.contains_key(field_name)
            && (new_field.required || new_field.required_when.is_some())
        {
            reasons.push(format!(
                "new field '{path}.{field_name}' was added as required"
            ));
        }
    }
}

fn diff_enum(
    old: &FieldDef,
    new: &FieldDef,
    field_reason: impl Fn(&str) -> String,
    reasons: &mut Vec<String>,
) {
    let Some(new) = &new.enum_values else {
        return;
    };
    let Some(old) = &old.enum_values else {
        reasons.push(field_reason("added an enum constraint"));
        return;
    };
    for value in old.iter().filter(|value| !new.contains(value)) {
        reasons.push(field_reason(&format!("enum value '{value}' was removed")));
    }
}
