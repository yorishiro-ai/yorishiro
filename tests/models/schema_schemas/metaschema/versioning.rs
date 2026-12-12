use serde_json::json;
/// Tests for metaschema versioning: backward compatibility checks.
use yorishiro::models::schema_schemas::metaschema::{MetaSchemaDefinition, VersioningDiff, diff};

fn parse(value: serde_json::Value) -> MetaSchemaDefinition {
    serde_json::from_value(value).expect("valid metaschema json")
}

#[test]
fn breaking_changes_are_reported() {
    let cases = [
        // removing field is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "title": { "type": "string" }, "note": { "type": "string" }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string" } } } }
            }),
        ),
        // making field required is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string" } } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string", "required": true } } } }
            }),
        ),
        // changing field type is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "done": { "type": "boolean" } } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "done": { "type": "string" } } } }
            }),
        ),
        // removing entity type is breaking
        (
            json!({
                "name": "n",
                "entity_types": {
                    "task": { "fields": { "title": { "type": "string" } } },
                    "project": { "fields": { "title": { "type": "string" } } }
                }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string" } } } }
            }),
        ),
        // changing relation type target is breaking
        (
            json!({
                "name": "n",
                "entity_types": {
                    "task": { "fields": {} }, "project": { "fields": {} }, "epic": { "fields": {} }
                },
                "relation_types": { "belongs_to": { "source": "task", "target": "project" } }
            }),
            json!({
                "name": "n",
                "entity_types": {
                    "task": { "fields": {} }, "project": { "fields": {} }, "epic": { "fields": {} }
                },
                "relation_types": { "belongs_to": { "source": "task", "target": "epic" } }
            }),
        ),
        // adding new required field is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string" } } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "title": { "type": "string" },
                    "priority": { "type": "integer", "required": true }
                } } }
            }),
        ),
        // renaming relation type is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {} }, "project": { "fields": {} } },
                "relation_types": { "belongs_to": { "source": "task", "target": "project" } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {} }, "project": { "fields": {} } },
                "relation_types": { "part_of": { "source": "task", "target": "project" } }
            }),
        ),
    ];
    for (old, new) in cases {
        let d = diff(&parse(old.clone()), &parse(new.clone()));
        assert!(d.is_breaking, "{old} -> {new}: {:?}", d.reasons);
    }
}

#[test]
fn breaking_changes_to_nested_fields_are_reported() {
    let cases = [
        // removing nested object field is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" },
                            "city": { "type": "string" }
                        }
                    }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" }
                        }
                    }
                } } }
            }),
        ),
        // adding required nested object field is breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" }
                        }
                    }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" },
                            "postal_code": { "type": "string", "required": true }
                        }
                    }
                } } }
            }),
        ),
    ];
    for (old, new) in cases {
        let d = diff(&parse(old.clone()), &parse(new.clone()));
        assert!(d.is_breaking, "{old} -> {new}: {:?}", d.reasons);
    }
}

#[test]
fn non_breaking_changes_are_accepted() {
    let cases = [
        // adding optional field is non breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": { "title": { "type": "string", "required": true } } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "title": { "type": "string", "required": true },
                    "note": { "type": "string" }
                } } }
            }),
        ),
        // adding enum value is non breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "status": { "type": "string", "enum": ["active"] }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "status": { "type": "string", "enum": ["active", "done"] }
                } } }
            }),
        ),
        // adding new entity type and relation type is non breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {} } }
            }),
            json!({
                "name": "n",
                "entity_types": {
                    "task": { "fields": {} },
                    "project": { "fields": {} }
                },
                "relation_types": { "belongs_to": { "source": "task", "target": "project" } }
            }),
        ),
        // removing enum constraint entirely is non breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "status": { "type": "string", "enum": ["active", "done"] }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "status": { "type": "string" }
                } } }
            }),
        ),
        // adding optional nested object field is non breaking
        (
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" }
                        }
                    }
                } } }
            }),
            json!({
                "name": "n",
                "entity_types": { "task": { "fields": {
                    "address": {
                        "type": "object",
                        "properties": {
                            "street": { "type": "string" },
                            "postal_code": { "type": "string" }
                        }
                    }
                } } }
            }),
        ),
        // description only change is non breaking
        (
            json!({
                "name": "n",
                "description": "old description",
                "entity_types": { "task": { "description": "old", "fields": { "title": { "type": "string" } } } }
            }),
            json!({
                "name": "n",
                "description": "new description",
                "entity_types": { "task": { "description": "new", "fields": { "title": { "type": "string" } } } }
            }),
        ),
    ];
    for (old, new) in cases {
        let d = diff(&parse(old.clone()), &parse(new.clone()));
        assert!(!d.is_breaking, "{old} -> {new}: {:?}", d.reasons);
    }
}

fn diff_field(old_attrs: serde_json::Value, new_attrs: serde_json::Value) -> VersioningDiff {
    let build = |attrs: serde_json::Value| {
        let mut field = json!({ "type": "string" });
        let serde_json::Value::Object(extra) = attrs else {
            panic!("field attributes must be a JSON object");
        };
        field.as_object_mut().unwrap().extend(extra);
        parse(json!({
            "name": "n",
            "entity_types": { "task": { "fields": { "f": field } } }
        }))
    };
    diff(&build(old_attrs), &build(new_attrs))
}

/// Every constraint that can invalidate data which was valid a moment ago.
/// `maximum`/`maxLength`/`maxItems` are here for a reason that the "raised its minimum" cases do not share: those three compare `new < old`, and `Option`'s ordering puts `None` *below* every `Some`, so `Some(10) < None` is false.
#[test]
fn tightening_a_constraint_is_breaking() {
    for (label, old_attrs, new_attrs) in [
        ("added a format", json!({}), json!({ "format": "email" })),
        (
            "changed the format",
            json!({ "format": "email" }),
            json!({ "format": "uri" }),
        ),
        ("added a minimum", json!({}), json!({ "minimum": 1 })),
        (
            "raised the minimum",
            json!({ "minimum": 1 }),
            json!({ "minimum": 5 }),
        ),
        ("added a maximum", json!({}), json!({ "maximum": 10 })),
        (
            "lowered the maximum",
            json!({ "maximum": 10 }),
            json!({ "maximum": 5 }),
        ),
        ("added a minLength", json!({}), json!({ "minLength": 1 })),
        (
            "raised the minLength",
            json!({ "minLength": 1 }),
            json!({ "minLength": 5 }),
        ),
        ("added a maxLength", json!({}), json!({ "maxLength": 10 })),
        (
            "lowered the maxLength",
            json!({ "maxLength": 10 }),
            json!({ "maxLength": 5 }),
        ),
        ("added a pattern", json!({}), json!({ "pattern": "^a" })),
        (
            "changed the pattern",
            json!({ "pattern": "^a" }),
            json!({ "pattern": "^b" }),
        ),
        ("added a minItems", json!({}), json!({ "minItems": 1 })),
        (
            "raised the minItems",
            json!({ "minItems": 1 }),
            json!({ "minItems": 5 }),
        ),
        ("added a maxItems", json!({}), json!({ "maxItems": 10 })),
        (
            "lowered the maxItems",
            json!({ "maxItems": 10 }),
            json!({ "maxItems": 5 }),
        ),
        (
            "added uniqueItems",
            json!({}),
            json!({ "uniqueItems": true }),
        ),
    ] {
        let d = diff_field(old_attrs, new_attrs);
        assert!(
            d.is_breaking,
            "{label} must be breaking, but diff reported none"
        );
        assert!(
            d.reasons.iter().any(|r| r.contains("task.f")),
            "{label}: the reason should name the field: {:?}",
            d.reasons
        );
    }
}

/// The mirror image.
/// Widening a constraint can only make previously-invalid data valid, so it must not force a new version: otherwise every relaxation costs a migration for nothing.
#[test]
fn loosening_a_constraint_is_non_breaking() {
    for (label, old_attrs, new_attrs) in [
        (
            "dropped the format",
            json!({ "format": "email" }),
            json!({}),
        ),
        ("dropped the minimum", json!({ "minimum": 5 }), json!({})),
        (
            "lowered the minimum",
            json!({ "minimum": 5 }),
            json!({ "minimum": 1 }),
        ),
        ("dropped the maximum", json!({ "maximum": 5 }), json!({})),
        (
            "raised the maximum",
            json!({ "maximum": 5 }),
            json!({ "maximum": 10 }),
        ),
        (
            "dropped the minLength",
            json!({ "minLength": 5 }),
            json!({}),
        ),
        (
            "dropped the maxLength",
            json!({ "maxLength": 5 }),
            json!({}),
        ),
        (
            "raised the maxLength",
            json!({ "maxLength": 5 }),
            json!({ "maxLength": 10 }),
        ),
        ("dropped the pattern", json!({ "pattern": "^a" }), json!({})),
        ("dropped the minItems", json!({ "minItems": 5 }), json!({})),
        ("dropped the maxItems", json!({ "maxItems": 5 }), json!({})),
        (
            "dropped uniqueItems",
            json!({ "uniqueItems": true }),
            json!({}),
        ),
    ] {
        let d = diff_field(old_attrs, new_attrs);
        assert!(
            !d.is_breaking,
            "{label} must be non-breaking, but diff said: {:?}",
            d.reasons
        );
    }
}
