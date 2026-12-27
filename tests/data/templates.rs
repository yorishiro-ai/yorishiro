//! The built-in templates keep their prose searchable and their default filters satisfiable.

use serde_json::Value;
use yorishiro::models::schema_schemas::metaschema::{MetaSchemaDefinition, validate_definition};

/// Seeding stores the parsed definition, so a key the parser does not know would be dropped without an error.
fn assert_kept(source: &Value, stored: &Value) {
    if let Some(object) = source.as_object() {
        for (key, value) in object {
            assert!(!stored[key].is_null(), "{key} is dropped");
            assert_kept(value, &stored[key]);
        }
    } else if let Some(items) = source.as_array() {
        for (index, value) in items.iter().enumerate() {
            assert_kept(value, &stored[index]);
        }
    }
}

#[test]
fn official_templates_stay_searchable() {
    let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/src/templates");
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let template: Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        // Seeding writes the built-in definitions without validating them.
        let definition: MetaSchemaDefinition = serde_json::from_value(template.clone()).unwrap();
        validate_definition(&definition).unwrap();
        let mut body = template.clone();
        body.as_object_mut().unwrap().remove("id");
        assert_kept(&body, &serde_json::to_value(&definition).unwrap());
        for (name, entity) in template["entity_types"].as_object().unwrap() {
            let at = format!("{} {name}", template["name"]);
            let fields = entity["fields"].as_object().unwrap();
            assert!(
                fields.values().any(|field| field["x-embed"] == true),
                "{at} embeds nothing"
            );
            for prose in ["description", "body", "detail", "notes"] {
                if let Some(field) = fields.get(prose) {
                    assert_eq!(field["x-embed"], true, "{at} does not embed {prose}");
                }
            }
            // A record without the filtered field would drop out of every ordinary search.
            let filter = entity["x-search-default-filter"].as_object();
            for key in filter.into_iter().flat_map(serde_json::Map::keys) {
                assert_eq!(
                    fields[key]["required"], true,
                    "{at} filters on optional {key}"
                );
            }
            let states = fields
                .get("status")
                .and_then(|field| field["enum"].as_array());
            let has =
                |state: &str| states.is_some_and(|all| all.iter().any(|value| value == state));
            if has("active") && (has("archived") || has("inactive") || has("deprecated")) {
                assert_eq!(
                    entity["x-search-default-filter"]["status"], "active",
                    "{at} shows retired records in searches"
                );
            }
        }
    }
}
