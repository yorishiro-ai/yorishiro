use crate::requests::boot_request;
use axum::http::StatusCode;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait, IntoActiveModel, TransactionTrait};
use yorishiro::App;

use crate::requests::fixtures::{self, TenantArgs, TestTenant};

#[tokio::test]
async fn duplicate_source_ids_fail_the_import_without_persisting_records() {
    use serde_json::{Value, json};
    use uuid::Uuid;
    use yorishiro::models::{queue_job_lifecycles, schema_schemas};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let schema = json!({"kind":"schema", "record":{
            "schema_id":schema_id, "tenant_id":tenant.tenant_id, "workspace_id":tenant.workspace_id,
            "name":"duplicate-test", "version":1,
            "definition":{"name":"duplicate-test","entity_types":{"note":{
                "fields":{"title":{"type":"string"}}
            }},"relation_types":{}},
            "status":"active", "origin_template_id":null, "origin_status":"detached",
            "origin_snapshot":null, "origin_updated_at":null, "created_at":now
        }});
        let entity = json!({"kind":"entity", "record":{
            "entity_id":Uuid::new_v4(), "workspace_id":tenant.workspace_id, "schema_id":schema_id,
            "schema_version":1, "entity_type":"note", "data":{"title":"first"},
            "created_at":now, "updated_at":now
        }});
        for (kind, line, body) in [
            ("schema", 2, format!("{schema}\n{schema}\n")),
            ("entity", 3, format!("{schema}\n{entity}\n{entity}\n")),
        ] {
            let accepted = request
                .post("/api/import-jobs")
                .add_header("Authorization", &auth)
                .text(body)
                .await;
            accepted.assert_status(StatusCode::ACCEPTED);
            let id: Uuid = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
            crate::requests::jobs::finish_job(&ctx, id, "failed", None).await;
            let job = queue_job_lifecycles::Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
            let error = job.error.unwrap();
            assert!(
                error.contains(&format!("line {line}: duplicate source {kind} ID")),
                "{error}"
            );
            assert!(matches!(
                schema_schemas::get_workspace_schema(&ctx.db, tenant.workspace_id).await,
                Err(yorishiro::YorishiroError::NotFound { .. })
            ));
        }
    })
    .await;
}

#[tokio::test]
async fn importing_an_export_preserves_relation_status_and_remaps_endpoints() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let source = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", source.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;

        let mut original_ids = std::collections::HashMap::new();
        for title in ["source", "archived target", "active target"] {
            let response = fixtures::create_entity(
                &request,
                &auth,
                &json!({
                    "entity_type": "note", "data": {"title": title}
                }),
            )
            .await;
            original_ids.insert(title, response["entity_id"].clone());
        }
        for target in ["archived target", "active target"] {
            let response = request
                .post("/api/relations")
                .add_header("Authorization", &auth)
                .json(&json!({
                    "source_id": original_ids["source"], "target_id": original_ids[target],
                    "relation_type": "references"
                }))
                .await;
            response.assert_status(StatusCode::CREATED);
            let relation = response.json::<Value>();
            assert_eq!(relation["status"], "active");
            if target == "archived target" {
                let id = relation["relation_id"].as_str().unwrap();
                let response = request
                    .patch(&format!("/api/relations/{id}"))
                    .add_header("Authorization", &auth)
                    .json(&json!({"status": "archived"}))
                    .await;
                response.assert_status_ok();
                assert_eq!(response.json::<Value>()["status"], "archived");
            }
        }
        let export = request
            .get("/api/export")
            .add_header("Authorization", auth)
            .await;
        export.assert_status_ok();

        let destination = fixtures::create_workspace(&ctx, source.tenant_id, "restored").await;
        let key = fixtures::issue_access_key(&ctx, destination.id, source.owner_id).await;
        let auth = format!("Bearer {key}");
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .text(export.text())
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;

        let entities = request
            .get("/api/entities?entity_type=note")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        entities.assert_status_ok();
        let entities = entities.json::<Vec<Value>>();
        assert_eq!(entities.len(), original_ids.len());
        let imported_id = |title: &str| {
            let entity = entities
                .iter()
                .find(|row| row["data"]["title"] == title)
                .unwrap();
            let id = &entity["entity_id"];
            assert_ne!(id, &original_ids[title]);
            id
        };
        let relations = request
            .get("/api/relations")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        relations.assert_status_ok();
        let relations = relations.json::<Vec<Value>>();
        assert_eq!(relations.len(), 2);
        for (target, status) in [("archived target", "archived"), ("active target", "active")] {
            let relation = relations
                .iter()
                .find(|row| &row["target_id"] == imported_id(target))
                .unwrap();
            assert_eq!(&relation["source_id"], imported_id("source"));
            assert_eq!(relation["status"], status);
        }
    })
    .await;
}

#[tokio::test]
async fn importing_an_export_preserves_each_entity_schema_version() {
    for required in [true, false] {
        assert_import_preserves_schema_versions(required, false).await;
    }
}

#[tokio::test]
async fn importing_an_export_preserves_an_archived_schema_head() {
    assert_import_preserves_schema_versions(true, true).await;
}

#[expect(
    clippy::future_not_send,
    reason = "the REST test client is thread-local"
)]
async fn assert_import_preserves_schema_versions(required: bool, archive_head: bool) {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(move |request, ctx| async move {
        let source = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", source.api_key);
        let mut fields = json!({"title": {"type": "string"}});
        for (version, data) in [
            (1, json!({"title": "first"})),
            (2, json!({"title": "second", "body": "added in v2"})),
        ] {
            if version == 2 {
                fields["body"] = json!({"type": "string", "required": required});
            }
            let schema = fixtures::create_schema(
                &request,
                &auth,
                &json!({"name": "note", "entity_types": {"note": {"fields": fields}}}),
            )
            .await;
            fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type": "note", "data": data}),
            )
            .await;
            if version == 2 && archive_head {
                let id = schema["schema"]["schema_id"].as_str().unwrap();
                request
                    .post(&format!("/api/schemas/{id}/versions/{version}/archive"))
                    .add_header("Authorization", &auth)
                    .await
                    .assert_status_ok();
            }
        }
        let export = request
            .get("/api/export")
            .add_header("Authorization", auth)
            .await;
        export.assert_status_ok();
        let destination = fixtures::create_workspace(&ctx, source.tenant_id, "restored").await;
        let key = fixtures::issue_access_key(&ctx, destination.id, source.owner_id).await;
        let auth = format!("Bearer {key}");
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .text(export.text())
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        let path = format!("/api/import-jobs/{id}");
        crate::requests::jobs::finish_via_api(&request, &ctx, id, &key, &path).await;
        let response = request
            .get("/api/entities?entity_type=note")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        response.assert_status_ok();
        let mut rows = response.json::<Vec<Value>>();
        rows.sort_by_key(|row| row["schema_version"].as_i64());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["schema_version"], 1);
        assert_eq!(rows[0]["data"], json!({"title": "first"}));
        assert_eq!(rows[1]["schema_version"], 2);
        assert_eq!(
            rows[1]["data"],
            json!({"title": "second", "body": "added in v2"})
        );
        let restored = request
            .get("/api/export")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        restored.assert_status_ok();
        let schemas: Vec<Value> = restored
            .text()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["kind"] == "schema")
            .map(|row| row["record"].clone())
            .collect();
        assert_eq!(schemas.len(), 2);
        for (schema, entity) in schemas.iter().zip(rows.iter()) {
            assert_eq!(schema["schema_id"], entity["schema_id"]);
        }
        assert_eq!(schemas[0]["status"], "archived");
        assert_eq!(
            schemas[1]["status"],
            if archive_head { "archived" } else { "active" }
        );
    })
    .await;
}

#[tokio::test]
async fn rest_import_accepts_a_large_workspace_export() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let source = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", source.api_key);
        fixtures::create_schema(
            &request,
            &auth,
            &json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}}),
        )
        .await;
        for _ in 0..3 {
            fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type":"note","data":{"title":"x".repeat(700_000)}}),
            )
            .await;
        }
        let export = request
            .get("/api/export")
            .add_header("Authorization", &auth)
            .await;
        export.assert_status_ok();
        let export = export.text();
        assert!((2_000_001..=8 * 1024 * 1024).contains(&export.len()));
        let destination = fixtures::create_workspace(&ctx, source.tenant_id, "restored").await;
        let key = fixtures::issue_access_key(&ctx, destination.id, source.owner_id).await;
        let auth = format!("Bearer {key}");
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .text(export)
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;
        let restored = request
            .get("/api/entities?entity_type=note")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .await;
        restored.assert_status_ok();
        assert_eq!(restored.json::<Vec<Value>>().len(), 3);
        request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", destination.id.to_string())
            .text(" ".repeat(8 * 1024 * 1024 + 1))
            .await
            .assert_status(StatusCode::PAYLOAD_TOO_LARGE);
    })
    .await;
}

#[tokio::test]
async fn import_status_is_scoped_to_workspace_permission_and_job_type() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant {
            tenant_id,
            workspace_id,
            owner_id: user_id,
            api_key: key,
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator = fixtures::create_iam_reader(&request, &ctx, tenant_id).await;
        let read_key = fixtures::create_key(&ctx.db, workspace_id, Some(administrator))
            .await
            .unwrap();
        let txn = TransactionTrait::begin(&ctx.db).await.unwrap();
        let other_workspace = yorishiro::models::tenancy::create_workspace(
            &txn,
            tenant_id,
            &format!("other-{}", uuid::Uuid::new_v4()),
            None,
        )
        .await
        .expect("create another workspace");
        txn.commit().await.unwrap();
        let other_key = fixtures::issue_access_key(&ctx, other_workspace.id, user_id).await;
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {key}"))
            .add_header("x-workspace-id", workspace_id.to_string())
            .text("")
            .await;
        assert_eq!(accepted.status_code(), StatusCode::ACCEPTED);
        let id = accepted.json::<serde_json::Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let path = format!("/api/import-jobs/{id}");
        let own = request
            .get(&path)
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(own.status_code(), StatusCode::OK);
        let root = fixtures::issue_tenant_key(&ctx, tenant_id, user_id).await;
        request
            .get(&path)
            .add_header("Authorization", format!("Bearer {root}"))
            .await
            .assert_status_ok();
        let ungranted = fixtures::create_member(&request, &ctx, tenant_id, "import-status").await;
        let ungranted = fixtures::issue_tenant_key(&ctx, tenant_id, ungranted.id).await;
        request
            .get(&path)
            .add_header("Authorization", format!("Bearer {ungranted}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .get(&path)
            .add_header("Authorization", format!("Bearer {ungranted}"))
            .add_header("x-workspace-id", workspace_id.to_string())
            .await
            .assert_status(StatusCode::FORBIDDEN);
        let foreign = request
            .get(&path)
            .add_header("Authorization", format!("Bearer {other_key}"))
            .add_header("x-workspace-id", other_workspace.id.to_string())
            .await;
        assert_eq!(foreign.status_code(), StatusCode::NOT_FOUND);
        request
            .get(&path)
            .add_header("Authorization", format!("Bearer {}", read_key.plaintext))
            .await
            .assert_status_ok();
        let wrong_type = request
            .get(&format!("/api/migration-jobs/{id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(wrong_type.status_code(), StatusCode::NOT_FOUND);
    })
    .await;
}

/// A schema line is only present in the import file when the exporting workspace's own schema is being restored.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one import checks cached schema resolution and replays committed effects to verify crash recovery does not duplicate entities"
)]
async fn import_resolves_a_pre_existing_schema_for_every_entity_line() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant { api_key: key, .. } =
            TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {key}");

        let schema_response = request
            .post("/api/schemas")
            .add_header("Authorization", auth.clone())
            .json(&fixtures::task_management())
            .await;
        assert_eq!(schema_response.status_code(), StatusCode::CREATED);
        let schema_id = schema_response.json::<serde_json::Value>()["schema"]["schema_id"]
            .as_str()
            .expect("schema id")
            .to_string();

        let [first, second] = ["first", "second"].map(|title| {
            serde_json::json!({
                        "kind": "entity",
                        "record": {
                            "entity_id": uuid::Uuid::new_v4(),
                            "workspace_id": uuid::Uuid::new_v4(),
                            "schema_id": schema_id,
                            "schema_version": 1,
                            "entity_type": "project",
                            "data": { "title": title, "status": "active" },
                            "created_at": chrono::Utc::now(),
                            "updated_at": chrono::Utc::now(),
                            "created_by": null,
                            "updated_by": null,
                        }
            })
        });
        let body = format!("{first}\n{second}\n");

        let import_response = request
            .post("/api/import-jobs")
            .add_header("Authorization", auth.clone())
            .text(body)
            .await;
        assert_eq!(
            import_response.status_code(),
            StatusCode::ACCEPTED,
            "response: {:?}",
            import_response.text()
        );
        let accepted: serde_json::Value = import_response.json();
        let id = fixtures::uuid(&accepted["import_job_id"]);
        let before = request
            .get("/api/entities?entity_type=project")
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(
            before.json::<Vec<serde_json::Value>>(),
            [] as [serde_json::Value; 0]
        );
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;
        let status = request
            .get(&format!("/api/import-jobs/{id}"))
            .add_header("Authorization", auth.clone())
            .await;
        assert_eq!(status.status_code(), StatusCode::OK, "{}", status.text());
        let completed: serde_json::Value = status.json();
        assert_eq!(completed["status"], "completed");
        let result = &completed["result"];
        assert_eq!(result["entities"], 2, "result: {result:?}");
        assert_eq!(result["schemas"], 0, "result: {result:?}");

        // Simulate a crash after effects commit but before lifecycle completion is persisted.
        let replay = ctx
            .db
            .begin_with_options(sea_orm::TransactionOptions {
                sqlite_transaction_mode: Some(sea_orm::SqliteTransactionMode::Immediate),
                ..Default::default()
            })
            .await
            .unwrap();
        // Direct write (c): puts the finished lifecycle back to queued to replay a delivery of a completed job, which no operation does.
        let mut lifecycle = yorishiro::models::queue_job_lifecycles::Entity::find_by_id(id)
            .one(&replay)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        lifecycle.status = Set("queued".to_owned());
        lifecycle.completed_at = Set(None);
        lifecycle.update(&replay).await.unwrap();
        let dispatch =
            yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(id)
                .one(&replay)
                .await
                .unwrap()
                .unwrap();
        yorishiro::models::queue_job_dispatch_outbox::rearm(
            &replay,
            id,
            dispatch.queue_name.unwrap(),
        )
        .await
        .unwrap();
        replay.commit().await.unwrap();
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;

        let list_response = request
            .get("/api/entities?entity_type=project")
            .add_header("Authorization", auth)
            .await;
        assert_eq!(list_response.status_code(), StatusCode::OK);
        let items: Vec<serde_json::Value> = list_response.json();
        assert_eq!(items.len(), 2, "items: {items:?}");
        let titles: std::collections::BTreeSet<_> = items
            .iter()
            .map(|item| item["data"]["title"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            titles,
            std::collections::BTreeSet::from(["first", "second"]),
            "both entities imported against the cached schema lookup, not just the first"
        );
    })
    .await;
}

#[tokio::test]
async fn embedding_jobs_of_an_import_keep_the_request_that_started_it() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::queue_job_lifecycles as lifecycles;
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema = request
            .post("/api/schemas")
            .add_header("Authorization", auth.clone())
            .json(&fixtures::task_management())
            .await;
        let schema_id = schema.json::<serde_json::Value>()["schema"]["schema_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let line = |title| {
            serde_json::json!({"kind": "entity", "record": {
                "entity_id": uuid::Uuid::new_v4(), "workspace_id": uuid::Uuid::new_v4(),
                "schema_id": schema_id, "schema_version": 1, "entity_type": "project",
                "data": { "title": title, "status": "active" },
                "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now(),
                "created_by": null, "updated_by": null,
            }})
        };
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", auth.clone())
            .add_header("x-request-id", "import-parent")
            .text(format!(
                "{}\n{}\n",
                line("first child"),
                line("second child")
            ))
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<serde_json::Value>()["import_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            id,
            &tenant.api_key,
            &format!("/api/import-jobs/{id}"),
        )
        .await;
        let children = lifecycles::Entity::find()
            .filter(lifecycles::Column::WorkspaceId.eq(tenant.workspace_id))
            .filter(lifecycles::Column::JobName.eq("embedding_sync"))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(children.len(), 2, "one embedding job per imported entity");
        assert!(
            children
                .iter()
                .all(|job| job.request_id.as_deref() == Some("import-parent")),
            "{children:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn the_queue_payload_names_the_import_body_and_never_carries_it() {
    use sea_orm::EntityTrait;
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let body = "{\"kind\":\"relation\",\"record\":{\"marker\":\"payload-secret-text\"}}\n";
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .text(body)
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id: uuid::Uuid = fixtures::uuid(&accepted.json::<serde_json::Value>()["import_job_id"]);
        let outbox =
            yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
        let payload = outbox.payload.to_string();
        assert!(!payload.contains("payload-secret-text"), "{payload}");
        assert!(outbox.payload["staging_id"].is_string(), "{payload}");
        let staged = yorishiro::models::import_staging::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].body, body);
        crate::requests::jobs::finish_job(
            &ctx,
            id,
            "failed",
            Some((&request, &tenant.api_key, &format!("/api/import-jobs/{id}"))),
        )
        .await;
    })
    .await;
}

#[tokio::test]
async fn importing_an_export_reuses_the_source_schema_name_when_it_is_free() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let source = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", source.api_key);
        let body_id = fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "note",
                "schema_name": "inventory",
                "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
            }),
        )
        .await["schema"]["schema_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let export = request
            .get("/api/export")
            .add_header("Authorization", &auth)
            .await;
        export.assert_status_ok();
        assert!(
            export.text().contains(r#""schema_body_name":"inventory""#),
            "the export names the source schema body"
        );
        // Free the name by removing the source schema, as a move to another workspace would.
        request
            .delete(&format!("/api/schemas/{body_id}?all_versions=true"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);

        let destination = fixtures::create_workspace(&ctx, source.tenant_id, "restored").await;
        let key = fixtures::issue_access_key(&ctx, destination.id, source.owner_id).await;
        let auth = format!("Bearer {key}");
        let workspace = destination.id.to_string();
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .text(export.text())
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        let path = format!("/api/import-jobs/{id}");
        crate::requests::jobs::finish_via_api(&request, &ctx, id, &key, &path).await;

        let schemas = request
            .get("/api/schemas")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .await;
        schemas.assert_status_ok();
        let schemas: Vec<Value> = schemas.json();
        let body_id = schemas[0]["schema_id"].as_str().unwrap();
        let body = request
            .get(&format!("/api/schemas/{body_id}"))
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .await;
        body.assert_status_ok();
        assert_eq!(body.json::<Value>()["name"], "inventory");
    })
    .await;
}

#[tokio::test]
async fn importing_an_export_keeps_a_generated_name_when_the_source_name_is_taken() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let source = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", source.api_key);
        fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "note",
                "schema_name": "inventory",
                "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
            }),
        )
        .await;
        let export = request
            .get("/api/export")
            .add_header("Authorization", &auth)
            .await;
        export.assert_status_ok();

        let destination = fixtures::create_workspace(&ctx, source.tenant_id, "restored").await;
        let key = fixtures::issue_access_key(&ctx, destination.id, source.owner_id).await;
        let auth = format!("Bearer {key}");
        let workspace = destination.id.to_string();
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .text(export.text())
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id = fixtures::uuid(&accepted.json::<Value>()["import_job_id"]);
        let path = format!("/api/import-jobs/{id}");
        crate::requests::jobs::finish_via_api(&request, &ctx, id, &key, &path).await;

        let schemas = request
            .get("/api/schemas")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .await;
        schemas.assert_status_ok();
        let schemas: Vec<Value> = schemas.json();
        let body_id = schemas[0]["schema_id"].as_str().unwrap();
        let body = request
            .get(&format!("/api/schemas/{body_id}"))
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", &workspace)
            .await;
        body.assert_status_ok();
        assert!(
            body.json::<Value>()["name"]
                .as_str()
                .unwrap()
                .starts_with("schema-")
        );
    })
    .await;
}

/// Creation refuses a blank upstream, and no later write can add one, so an import refuses it too.
#[tokio::test]
async fn importing_a_blank_upstream_is_refused() {
    use serde_json::json;
    use yorishiro::models::transfer::import::import_jsonl;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let schema_id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now();
        let schema = json!({"kind":"schema", "record":{
            "schema_id":schema_id, "tenant_id":tenant.tenant_id, "workspace_id":tenant.workspace_id,
            "name":"upstream-test", "version":1,
            "definition":{"name":"upstream-test","entity_types":{"note":{
                "fields":{"title":{"type":"string"}}
            }},"relation_types":{}},
            "status":"active", "origin_template_id":null, "origin_status":"detached",
            "origin_snapshot":null, "origin_updated_at":null, "created_at":now
        }});
        let entity = json!({"kind":"entity", "record":{
            "entity_id":uuid::Uuid::new_v4(), "workspace_id":tenant.workspace_id,
            "schema_id":schema_id, "schema_version":1, "entity_type":"note",
            "data":{"title":"first"}, "created_at":now, "updated_at":now,
            "provenance":{"origin_kind":"researched",
                "upstream":{"name":" ", "fingerprint":"", "stated":"after_use"}}
        }});
        let txn = ctx.db.begin().await.unwrap();
        let error = import_jsonl(
            &txn,
            tenant.tenant_id,
            tenant.workspace_id,
            None,
            format!("{schema}\n{entity}\n").as_bytes(),
        )
        .await
        .err()
        .expect("a blank upstream is refused");
        assert!(
            error.to_string().contains("an upstream needs a name"),
            "{error}"
        );
    })
    .await;
}

/// An import may carry keys an earlier version of the schema declared, but no key that no version declares.
#[tokio::test]
async fn importing_accepts_only_keys_some_schema_version_declares() {
    use serde_json::json;
    use yorishiro::models::transfer::import::import_jsonl;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let schema_id = uuid::Uuid::new_v4();
        let now = chrono::Utc::now();
        let schema = |version: i32, status: &str, fields: serde_json::Value| {
            json!({"kind":"schema", "record":{
                "schema_id":schema_id, "tenant_id":tenant.tenant_id, "workspace_id":tenant.workspace_id,
                "name":"keys-test", "version":version,
                "definition":{"name":"keys-test","entity_types":{"note":{"fields":fields}},"relation_types":{}},
                "status":status, "origin_template_id":null, "origin_status":"detached",
                "origin_snapshot":null, "origin_updated_at":null, "created_at":now
            }})
        };
        let old = schema(
            1,
            "archived",
            json!({"title":{"type":"string"},"old":{"type":"string"}}),
        );
        let new = schema(2, "active", json!({"title":{"type":"string"}}));
        for (key, accepted) in [("old", true), ("bogus", false)] {
            let entity = json!({"kind":"entity", "record":{
                "entity_id":uuid::Uuid::new_v4(), "workspace_id":tenant.workspace_id,
                "schema_id":schema_id, "schema_version":2, "entity_type":"note",
                "data":{"title":"first", key:"value"}, "created_at":now, "updated_at":now
            }});
            let txn = ctx.db.begin().await.unwrap();
            let result = import_jsonl(
                &txn,
                tenant.tenant_id,
                tenant.workspace_id,
                None,
                format!("{old}\n{new}\n{entity}\n").as_bytes(),
            )
            .await;
            // Dropping `txn` rolls the import back before the next case.
            assert_eq!(result.is_ok(), accepted, "{key}");
        }
    })
    .await;
}
