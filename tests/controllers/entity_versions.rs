//! Entity versioning: history, delete markers, restore, suspension and permanent purging.

use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn versioning_keeps_history_delete_markers_and_restores_states() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let versioning_path = format!("/api/workspaces/{}/versioning", tenant.workspace_id);

        let enabled = request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await;
        enabled.assert_status_ok();
        assert_eq!(enabled.json::<Value>()["versioning"], "enabled");
        let read = request
            .get(&versioning_path)
            .add_header("Authorization", &auth)
            .await;
        read.assert_status_ok();
        assert_eq!(read.json::<Value>()["versioning"], "enabled");

        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"notes","entity_types":{"note":{"fields":{"value":{"type":"string"}}}}}))
            .await
            .assert_status(StatusCode::CREATED);
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"value":"one"}}))
            .await;
        created.assert_status(StatusCode::CREATED);
        let created: Value = created.json();
        assert_eq!(created["version"], 1);
        let id = created["entity_id"].as_str().unwrap().to_owned();
        let versions_path = format!("/api/entities/{id}/versions");

        let updated = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"two"}}))
            .await;
        updated.assert_status_ok();
        assert_eq!(updated.json::<Value>()["version"], 2);

        let listed = request
            .get(&versions_path)
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed: Vec<Value> = listed.json();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["version"], 2);
        assert_eq!(listed[1]["version"], 1);
        assert_eq!(listed[1]["data"]["value"], "one");

        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let visible = request
            .get("/api/entities")
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(visible.json::<Vec<Value>>().len(), 0);
        let retained = request
            .get(&versions_path)
            .add_header("Authorization", &auth)
            .await;
        retained.assert_status_ok();
        assert_eq!(retained.json::<Vec<Value>>().len(), 2);

        let restored = request
            .post(&format!("{versions_path}/1/restore"))
            .add_header("Authorization", &auth)
            .await;
        restored.assert_status_ok();
        let restored: Value = restored.json();
        assert_eq!(restored["version"], 3);
        assert_eq!(restored["data"]["value"], "one");

        request
            .delete(&format!("{versions_path}/3"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .delete(&format!("{versions_path}/2"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .get(&format!("{versions_path}/2"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);

        let suspended = request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "suspended"}))
            .await;
        suspended.assert_status_ok();
        let overwritten = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"three"}}))
            .await;
        overwritten.assert_status_ok();
        assert_eq!(overwritten.json::<Value>()["version"], 3);
        let during_suspension = request
            .get(&versions_path)
            .add_header("Authorization", &auth)
            .await;
        let during_suspension: Vec<Value> = during_suspension.json();
        assert_eq!(during_suspension.len(), 2);
        assert_eq!(during_suspension[0]["version"], 3);
        assert_eq!(during_suspension[0]["data"]["value"], "three");

        request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        let resumed = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"four"}}))
            .await;
        resumed.assert_status_ok();
        assert_eq!(resumed.json::<Value>()["version"], 4);
        request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "disabled"}))
            .await
            .assert_status(StatusCode::CONFLICT);

        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        for version in [4, 3, 1] {
            request
                .delete(&format!("{versions_path}/{version}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NO_CONTENT);
        }
        let gone = request
            .get(&versions_path)
            .add_header("Authorization", &auth)
            .await;
        gone.assert_status_ok();
        assert!(gone.json::<Vec<Value>>().is_empty());
        request
            .get(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}
