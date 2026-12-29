#[cfg(feature = "enterprise")]
mod requests;

use axum::http::StatusCode;
use serde_json::Value;
use yorishiro::App;
use yorishiro::models::access_keys::WORKSPACE_HEADER;

use crate::requests::boot_request;

#[tokio::test]
async fn caller_identity_advertises_its_optional_workspace_selector() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let response = request.get("/docs/openapi.json").await;
        response.assert_status(StatusCode::OK);
        let document: Value = response.json();
        let operation = &document["paths"]["/api/caller-identity"]["get"];
        let header = operation["parameters"]
            .as_array()
            .expect("caller identity parameters")
            .iter()
            .find(|parameter| parameter["in"] == "header" && parameter["name"] == WORKSPACE_HEADER)
            .expect("workspace selector");
        assert_eq!(header["schema"]["format"], "uuid");
        assert_ne!(header["required"], true);
    })
    .await;
}

fn resolve<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    schema["$ref"]
        .as_str()
        .and_then(|reference| document.pointer(reference.strip_prefix('#').unwrap_or(reference)))
        .unwrap_or(schema)
}

fn properties(document: &Value, schema: &Value) -> serde_json::Map<String, Value> {
    resolve(document, schema)["properties"]
        .as_object()
        .cloned()
        .unwrap_or_default()
}

/// Resolves a reference and an optional wrapper such as `anyOf: [object, null]` to the object schema.
fn object<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    let schema = resolve(document, schema);
    schema["anyOf"]
        .as_array()
        .and_then(|branches| branches.iter().find(|branch| branch["type"] != "null"))
        .map_or(schema, |branch| resolve(document, branch))
}

#[tokio::test]
async fn memory_provenance_and_relation_references_are_advertised() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let response = request.get("/docs/openapi.json").await;
        response.assert_status(StatusCode::OK);
        let document: Value = response.json();
        let body = |path: &str, method: &str| {
            properties(
                &document,
                &document["paths"][path][method]["requestBody"]["content"]["application/json"]
                    ["schema"],
            )
        };
        let response_body = |path: &str, method: &str| {
            properties(
                &document,
                &document["paths"][path][method]["responses"]["200"]["content"]
                    ["application/json"]["schema"],
            )
        };

        for (path, method) in [("/api/entities", "post"), ("/api/entities/{entity_id}", "put")] {
            assert!(
                body(path, method).contains_key("provenance"),
                "{method} {path} advertises provenance"
            );
        }
        let entity = response_body("/api/entities/{entity_id}", "get");
        for field in ["provenance", "precedent", "lapsed_quotes"] {
            assert!(entity.contains_key(field), "{field}");
        }
        let create_entity = body("/api/entities", "post");
        let provenance = object(&document, &create_entity["provenance"]);
        let origin = resolve(&document, &provenance["properties"]["origin_kind"]);
        let origins = origin["enum"]
            .as_array()
            .unwrap_or_else(|| panic!("origin kinds in {provenance}"));
        for kind in ["researched", "decided", "absent"] {
            assert!(origins.iter().any(|value| value == kind), "{kind}");
        }
        for field in [
            "usable_scope",
            "invalidating_events",
            "unverified_scopes",
        ] {
            assert!(provenance["properties"].get(field).is_some(), "{field}");
        }

        let relation = response_body("/api/relations/{relation_id}", "get");
        for field in [
            "stale",
            "reference_version",
            "reference_updated_at",
            "referenced_at",
            "verified_by",
            "verification_method",
            "verified_at",
            "doubt_after",
            "demotion_reason",
            "demoted_at",
        ] {
            assert!(relation.contains_key(field), "{field}");
        }
        let status = resolve(&document, &relation["status"]);
        assert!(
            status["enum"]
                .as_array()
                .expect("relation statuses")
                .iter()
                .any(|value| value == "reference")
        );
        let update = body("/api/relations/{relation_id}", "patch");
        for field in [
            "status",
            "verification_method",
            "doubt_after",
            "demotion_reason",
            "refresh_reference",
        ] {
            assert!(update.contains_key(field), "{field}");
        }
        let stale_filter = document["paths"]["/api/relations"]["get"]["parameters"]
            .as_array()
            .expect("relation list parameters")
            .iter()
            .any(|parameter| parameter["name"] == "stale");
        assert!(stale_filter, "list_relations advertises the stale filter");
    })
    .await;
}
