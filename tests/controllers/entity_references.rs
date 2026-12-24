use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one flow declares, repeats, refuses and reads back the evidence"
)]
async fn declarations_count_per_outcome_and_summarize_by_record() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema =
            json!({"name":"evidence","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&schema)
            .await
            .assert_status(StatusCode::CREATED);

        let mut created = Vec::new();
        for title in ["first", "second", "unrecorded"] {
            let response = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type":"note","data":{"title":title}}))
                .await;
            response.assert_status(StatusCode::CREATED);
            created.push(
                response.json::<Value>()["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }
        let (first, second, unrecorded) = (&created[0], &created[1], &created[2]);

        request
            .post("/api/entity-references")
            .add_header("Authorization", &auth)
            .json(&json!({"references":[
                {"entity_id":first,"scene":"chat","outcome":"returned","version":1},
                {"entity_id":first,"scene":"chat","outcome":"used","version":1},
                {"entity_id":first,"scene":"search","outcome":"ignored"},
                {"entity_id":second,"scene":"chat","outcome":"changed_decision","version":1}
            ]}))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // The same key increments instead of inserting again.
        request
            .post("/api/entity-references")
            .add_header("Authorization", &auth)
            .json(&json!({"references":[{"entity_id":first,"scene":"chat","outcome":"used","version":2}]}))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // A scene is one word.
        request
            .post("/api/entity-references")
            .add_header("Authorization", &auth)
            .json(&json!({"references":[{"entity_id":first,"scene":"two words","outcome":"used"}]}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

        // An unknown record is refused rather than recorded.
        request
            .post("/api/entity-references")
            .add_header("Authorization", &auth)
            .json(&json!({"references":[{"entity_id":Uuid::new_v4(),"scene":"chat","outcome":"used"}]}))
            .await
            .assert_status(StatusCode::NOT_FOUND);

        let summary = request
            .get(&format!("/api/entities/{first}/references"))
            .add_header("Authorization", &auth)
            .await;
        summary.assert_status_ok();
        let summary: Value = summary.json();
        let outcomes = summary["outcomes"].as_array().unwrap();
        let count = |name: &str| {
            outcomes
                .iter()
                .find(|outcome| outcome["outcome"] == name)
                .map(|outcome| outcome["count"].as_i64().unwrap())
        };
        assert_eq!(count("used"), Some(2));
        assert_eq!(count("returned"), Some(1));
        assert_eq!(count("ignored"), Some(1));
        assert!(summary["last_used_at"].is_string());

        let batch = request
            .get(&format!(
                "/api/entity-references?entity_ids={first},{second},{unrecorded}"
            ))
            .add_header("Authorization", &auth)
            .await;
        batch.assert_status_ok();
        let batch: Vec<Value> = batch.json();
        assert_eq!(batch.len(), 3);
        let by_id = |id: &str| batch.iter().find(|summary| summary["entity_id"] == id).unwrap();
        assert!(
            by_id(second)["last_used_at"].is_string(),
            "a changed decision counts as used: {}",
            by_id(second)
        );
        assert_eq!(by_id(unrecorded)["outcomes"], json!([]));
        assert_eq!(by_id(unrecorded)["last_used_at"], Value::Null);

        // A repeated ID describes the same evidence in every occurrence.
        let repeated = request
            .get(&format!("/api/entity-references?entity_ids={first},{first}"))
            .add_header("Authorization", &auth)
            .await;
        repeated.assert_status_ok();
        let repeated: Vec<Value> = repeated.json();
        assert_eq!(repeated.len(), 2);
        assert_eq!(repeated[0], repeated[1]);
        assert_ne!(repeated[0]["outcomes"], json!([]));
    })
    .await;
}

/// A summary read selects the workspace, so it cannot disclose another workspace's evidence.
#[tokio::test]
async fn summaries_stay_inside_the_selected_workspace() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema =
            json!({"name":"evidence","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});

        // A second workspace of the same tenant holds a record with evidence.
        let admin =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let second = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {admin}"))
            .json(&json!({"resource_tags":{"Name":"other"}}))
            .await;
        second.assert_status(StatusCode::CREATED);
        let second_workspace: Uuid = serde_json::from_value(second.json::<Value>()["workspace_id"].clone())
            .expect("second workspace");
        let second_key =
            crate::requests::fixtures::issue_access_key(&ctx, second_workspace, tenant.owner_id)
                .await;
        request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {second_key}"))
            .add_header("x-workspace-id", second_workspace.to_string())
            .json(&schema)
            .await
            .assert_status(StatusCode::CREATED);
        let other = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {second_key}"))
            .add_header("x-workspace-id", second_workspace.to_string())
            .json(&json!({"entity_type":"note","data":{"title":"other"}}))
            .await;
        other.assert_status(StatusCode::CREATED);
        let other = other.json::<Value>()["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .post("/api/entity-references")
            .add_header("Authorization", format!("Bearer {second_key}"))
            .add_header("x-workspace-id", second_workspace.to_string())
            .json(&json!({"references":[{"entity_id":other,"scene":"chat","outcome":"used"}]}))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        // Reading from the first workspace must not return the second one's evidence.
        let read = request
            .get(&format!("/api/entity-references?entity_ids={other}"))
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", tenant.workspace_id.to_string())
            .await;
        read.assert_status(StatusCode::NOT_FOUND);

        // An ID that names no live record is refused on the read path too.
        request
            .get(&format!("/api/entity-references?entity_ids={}", Uuid::new_v4()))
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", tenant.workspace_id.to_string())
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one workspace is declared against once, then inventoried under each filter"
)]
async fn an_inventory_finds_records_by_what_was_declared_about_them() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"evidence","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}}))
            .await
            .assert_status(StatusCode::CREATED);
        let mut ids = std::collections::BTreeMap::new();
        for title in ["used", "decided", "untouched", "ignored"] {
            let response = request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type":"note","data":{"title":title}}))
                .await;
            response.assert_status(StatusCode::CREATED);
            ids.insert(
                title,
                response.json::<Value>()["entity_id"].as_str().unwrap().to_owned(),
            );
        }
        request
            .post("/api/entity-references")
            .add_header("Authorization", &auth)
            .json(&json!({"references":[
                {"entity_id":ids["used"],"scene":"chat","outcome":"returned"},
                {"entity_id":ids["used"],"scene":"search","outcome":"returned"},
                {"entity_id":ids["used"],"scene":"chat","outcome":"used"},
                {"entity_id":ids["decided"],"scene":"chat","outcome":"changed_decision"},
                {"entity_id":ids["ignored"],"scene":"chat","outcome":"ignored"}
            ]}))
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let inventory = |query: String| {
            let request = &request;
            let auth = &auth;
            async move {
                let response = request
                    .get(&format!("/api/entity-references?{query}"))
                    .add_header("Authorization", auth)
                    .await;
                response.assert_status_ok();
                response.json::<Vec<Value>>()
            }
        };
        let named = |summaries: &[Value]| -> Vec<String> {
            let mut found: Vec<String> = summaries
                .iter()
                .map(|summary| {
                    ids.iter()
                        .find(|(_, id)| summary["entity_id"] == id.as_str())
                        .map(|(title, _)| (*title).to_owned())
                        .expect("a known record")
                })
                .collect();
            found.sort();
            found
        };

        let everything = inventory(String::new()).await;
        assert_eq!(named(&everything), ["decided", "ignored", "untouched", "used"]);
        let used = everything
            .iter()
            .find(|summary| summary["entity_id"] == ids["used"].as_str())
            .unwrap();
        assert_eq!(used["returned_count"], 2, "{used}");
        assert_eq!(used["used_count"], 1, "{used}");
        assert_eq!(used["use_rate"], 0.5, "{used}");
        let untouched = everything
            .iter()
            .find(|summary| summary["entity_id"] == ids["untouched"].as_str())
            .unwrap();
        assert!(untouched["use_rate"].is_null(), "{untouched}");

        assert_eq!(
            named(&inventory("never_referenced=true".into()).await),
            ["untouched"]
        );
        // Nothing was used since the year 2000, except what was just declared.
        assert_eq!(
            named(&inventory("last_used_before=2000-01-01T00:00:00Z".into()).await),
            ["ignored", "untouched"],
            "records never used qualify, used ones do not"
        );
        let later = (chrono::Utc::now() + chrono::Duration::hours(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert_eq!(
            named(&inventory(format!("last_used_before={later}")).await).len(),
            4,
            "no record has been used since an hour from now"
        );
        assert_eq!(
            named(&inventory("never_referenced=true&last_used_before=2000-01-01T00:00:00Z".into()).await),
            ["untouched"]
        );
        assert_eq!(inventory("limit=1".into()).await.len(), 1);

        request
            .get(&format!(
                "/api/entity-references?entity_ids={}&never_referenced=true",
                ids["used"]
            ))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}
