//! Entity versioning: history, delete markers, restore, suspension and permanent purging.

use axum::http::StatusCode;
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::fixtures::TestTenant;
use crate::requests::{boot_request, boot_request_with};

/// Enables versioning, stores one schema and creates an entity that has already been updated once.
#[expect(
    clippy::future_not_send,
    reason = "the test server's response future is not Send"
)]
async fn enabled_versioned_entity(
    request: &loco_rs::TestServer,
    auth: &str,
    workspace_id: Uuid,
) -> (String, String) {
    let versioning_path = format!("/api/workspaces/{workspace_id}/versioning");
    request
        .put(&versioning_path)
        .add_header("Authorization", auth)
        .json(&json!({"versioning": "enabled"}))
        .await
        .assert_status_ok();
    let read = request
        .get(&versioning_path)
        .add_header("Authorization", auth)
        .await;
    read.assert_status_ok();
    assert_eq!(read.json::<Value>()["versioning"], "enabled");

    crate::requests::fixtures::create_schema(
        request,
        auth,
        &json!({"name":"notes","entity_types":{"note":{"fields":{"value":{"type":"string"}}}}}),
    )
    .await;
    let created = request
        .post("/api/entities")
        .add_header("Authorization", auth)
        .json(&json!({"entity_type":"note","data":{"value":"one"}}))
        .await;
    created.assert_status(StatusCode::CREATED);
    let created: Value = created.json();
    assert_eq!(created["version"], 1);
    let id = created["entity_id"].as_str().unwrap().to_owned();
    let versions_path = format!("/api/entities/{id}/versions");

    let updated = request
        .put(&format!("/api/entities/{id}"))
        .add_header("Authorization", auth)
        .json(&json!({"data":{"value":"two"}}))
        .await;
    updated.assert_status_ok();
    assert_eq!(updated.json::<Value>()["version"], 2);
    (id, versions_path)
}

#[tokio::test]
async fn versioning_records_every_write() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (_id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;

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
    })
    .await;
}

#[tokio::test]
async fn versioning_delete_marker_keeps_history() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;

        let entity_id: Uuid = id.parse().unwrap();
        let token_before = yorishiro::models::entity_entities::Entity::find_by_id(entity_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .embedding_sync_token;
        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        // The marker carries a new sync token, so a vector still being computed from the live row cannot be published for an entity no read returns.
        let marker = yorishiro::models::entity_entities::Entity::find_by_id(entity_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(marker.deleted_at.is_some());
        assert_ne!(marker.embedding_sync_token, token_before);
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
    })
    .await;
}

#[tokio::test]
async fn restoring_a_delete_marker_does_not_reuse_a_purged_version() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;

        for (mode, purged) in [("enabled", 2), ("suspended", 3)] {
            request
                .delete(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NO_CONTENT);
            request
                .delete(&format!("{versions_path}/{purged}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NO_CONTENT);
            request
                .put(&format!(
                    "/api/workspaces/{}/versioning",
                    tenant.workspace_id
                ))
                .add_header("Authorization", &auth)
                .json(&json!({"versioning": mode}))
                .await
                .assert_status_ok();

            let restored = request
                .post(&format!("{versions_path}/1/restore"))
                .add_header("Authorization", &auth)
                .await;
            restored.assert_status_ok();
            assert_eq!(restored.json::<Value>()["version"], purged + 1);
            request
                .get(&format!("{versions_path}/{purged}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    })
    .await;
}

#[tokio::test]
async fn restoring_a_delete_marker_respects_the_entity_limit() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use yorishiro::models::workspace_workspaces;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;
        let entity_path = format!("/api/entities/{id}");
        let restore_path = format!("{versions_path}/1/restore");
        workspace_workspaces::ActiveModel {
            id: Set(tenant.workspace_id),
            max_entities: Set(Some(1)),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();

        request
            .post(&restore_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
        request
            .delete(&entity_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let replacement = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"value":"replacement"}}))
            .await;
        replacement.assert_status(StatusCode::CREATED);
        request
            .post(&restore_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::CONFLICT);
        request
            .get(&entity_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let replacement: Value = replacement.json();
        request
            .delete(&format!(
                "/api/entities/{}",
                replacement["entity_id"].as_str().unwrap()
            ))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        request
            .post(&restore_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
    })
    .await;
}

#[tokio::test]
async fn suspension_keeps_the_versions_written_while_enabled() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;
        let versioning_path = format!("/api/workspaces/{}/versioning", tenant.workspace_id);

        request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "suspended"}))
            .await
            .assert_status_ok();
        // The version written while enabled is kept; only the state written while suspended is replaced.
        for value in ["three", "again"] {
            let written = request
                .put(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .json(&json!({"data":{"value":value}}))
                .await;
            written.assert_status_ok();
            assert_eq!(written.json::<Value>()["version"], 3);
        }
        let history = async || {
            let listed = request
                .get(&versions_path)
                .add_header("Authorization", &auth)
                .await;
            numbered(&listed.json::<Vec<Value>>())
        };
        let listed = async |query: &str| {
            request
                .get(&format!("/api/entities{query}"))
                .add_header("Authorization", &auth)
                .await
                .json::<Vec<Value>>()
                .iter()
                .any(|entity| entity["entity_id"] == id.as_str())
        };
        let kept = [(2, "two".to_owned()), (1, "one".to_owned())];
        assert_eq!(
            history().await,
            [&[(3, "again".to_owned())], &kept[..]].concat()
        );

        // A suspended delete removes what suspension wrote and leaves a marker over the kept versions.
        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        assert_eq!(history().await, kept);
        assert!(listed("?deleted=true").await);
        assert!(!listed("").await);
        let restored = request
            .post(&format!("{versions_path}/2/restore"))
            .add_header("Authorization", &auth)
            .await;
        restored.assert_status_ok();
        assert_eq!(restored.json::<Value>()["version"], 4);
        assert!(listed("").await);
        assert!(!listed("?deleted=true").await);

        // Resuming keeps that state as history until the next suspended write replaces it.
        for (state, value) in [("enabled", "five"), ("suspended", "six")] {
            request
                .put(&versioning_path)
                .add_header("Authorization", &auth)
                .json(&json!({"versioning": state}))
                .await
                .assert_status_ok();
            request
                .put(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .json(&json!({"data":{"value":value}}))
                .await
                .assert_status_ok();
        }
        assert_eq!(
            history().await,
            [&[(6, "six".to_owned()), (5, "five".to_owned())], &kept[..]].concat()
        );
    })
    .await;
}

#[tokio::test]
async fn resumed_versioning_numbers_on_and_versions_purge_one_by_one() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let (id, versions_path) =
            enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;
        let versioning_path = format!("/api/workspaces/{}/versioning", tenant.workspace_id);
        request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "suspended"}))
            .await
            .assert_status_ok();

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
        assert_eq!(resumed.json::<Value>()["version"], 3);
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
        for version in [3, 2, 1] {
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
        assert_eq!(gone.json::<Vec<Value>>(), [] as [Value; 0]);
        request
            .get(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
    })
    .await;
}

/// Stored versions as `(number, value)`, in the order listed.
fn numbered(versions: &[Value]) -> Vec<(i64, String)> {
    versions
        .iter()
        .map(|version| {
            (
                version["version"].as_i64().unwrap(),
                version["data"]["value"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

/// Concurrent writes must not pick the same version number: each state the entity passed through has to appear exactly once, and the newest version has to describe the live row.
#[tokio::test]
async fn concurrent_updates_keep_the_history_in_step_with_the_entity() {
    if !crate::require_postgres_backend() {
        return;
    }
    // Each concurrent request needs a connection of its own.
    boot_request_with::<App, _, _>(
        &[("database.max_connections", 8.into())],
        |request, ctx| async move {
            let tenant = TestTenant::new(&request, &ctx).await;
            let auth = format!("Bearer {}", tenant.api_key);
            let (id, versions_path) =
                enabled_versioned_entity(&request, &auth, tenant.workspace_id).await;

            let path = format!("/api/entities/{id}");
            let (a, b, c) = tokio::join!(
                request
                    .put(&path)
                    .add_header("Authorization", &auth)
                    .json(&json!({"data":{"value":"left"}})),
                request
                    .put(&path)
                    .add_header("Authorization", &auth)
                    .json(&json!({"data":{"value":"middle"}})),
                request
                    .put(&path)
                    .add_header("Authorization", &auth)
                    .json(&json!({"data":{"value":"right"}})),
            );
            a.assert_status_ok();
            b.assert_status_ok();
            c.assert_status_ok();

            let entity = request
                .get(&path)
                .add_header("Authorization", &auth)
                .await
                .json::<Value>();
            assert_eq!(
                entity["version"], 5,
                "every write takes one version: {entity}"
            );

            let versions = request
                .get(&versions_path)
                .add_header("Authorization", &auth)
                .await
                .json::<Vec<Value>>();
            let numbers: Vec<i64> = versions
                .iter()
                .map(|version| version["version"].as_i64().unwrap())
                .collect();
            assert_eq!(
                numbers,
                vec![5, 4, 3, 2, 1],
                "no state is skipped or overwritten"
            );
            assert_eq!(
                versions[0]["data"], entity["data"],
                "the newest version must describe the live row"
            );
        },
    )
    .await;
}

/// A version row names the schema version its state was written against.
/// Restoring it puts that state back as it was, rather than revalidating it against a definition that has changed since.
#[tokio::test]
async fn restoring_a_version_keeps_the_schema_version_it_was_written_against() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::new(&request, &ctx).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let workspace_id = tenant.workspace_id;
        request
            .put(&format!("/api/workspaces/{workspace_id}/versioning"))
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"value":{"type":"string"}}}}})).await;
        let id = crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"value":"one"}})).await["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"two"}}))
            .await
            .assert_status_ok();
        // The active definition changes the field's type. The entity and both of its versions stay on version 1.
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"value":{"type":"integer"}}}}})).await;

        let restored = request
            .post(&format!("/api/entities/{id}/versions/1/restore"))
            .add_header("Authorization", &auth)
            .await;
        restored.assert_status_ok();
        let restored: Value = restored.json();
        assert_eq!(restored["data"]["value"], "one");
        assert_eq!(restored["schema_version"], 1);
        let row = yorishiro::models::entity_entities::Entity::find_by_id(id.parse::<Uuid>().unwrap())
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.schema_version, 1);
        assert_eq!(row.data["value"], "one");
        // The restored data is validated against the version it now claims, so it stays editable there.
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"three"}}))
            .await
            .assert_status_ok();
    })
    .await;
}
