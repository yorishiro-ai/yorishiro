use crate::requests::boot_request;
#[cfg(feature = "enterprise")]
use sea_orm::{ColumnTrait, QueryFilter};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::{entity_entities, schema_schemas};

use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn list_entities_rejects_pages_whose_offset_would_overflow() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        for (page, size) in [(u64::MAX, 50), (184_467_440_737_095_517, 100)] {
            request
                .get(&format!("/api/entities?page={page}&page_size={size}"))
                .add_header("Authorization", format!("Bearer {}", tenant.api_key))
                .await
                .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        }
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn entity_plan_quota_expires_but_manual_limit_remains() {
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    use std::sync::Arc;
    use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};
    let overrides = [("initializers.plan_policy_enabled", "true".into())];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = serde_json::from_value(serde_json::json!({
            "name":"quota-note", "entity_types":{"note":{"fields":{"title":{"type":"string"}}}}
        })).unwrap();
        let (schema, _) = schema_schemas::create_schema(&ctx.db, tenant.tenant_id, tenant.workspace_id, definition, schema_schemas::SchemaOrigin::Inherit).await.unwrap();
        // Direct write (a): seeds exactly Free's boundary without hundreds of embedding jobs, which no operation does in bulk.
        entity_entities::Entity::insert_many((0..500).map(|index| entity_entities::ActiveModel {
            id: Set(Uuid::now_v7()), workspace_id: Set(tenant.workspace_id), schema_id: Set(schema.id),
            schema_version: Set(schema.version), entity_type: Set("note".into()),
            data: Set(serde_json::json!({"title":format!("seed-{index}")})),
            embedding_sync_token: Set(Uuid::now_v7().to_string()),
            created_at: Set(chrono::Utc::now().into()), updated_at: Set(chrono::Utc::now().into()),
            ..Default::default()
        })).exec(&ctx.db).await.unwrap();
        let licence = |exp| ctx.shared_store.insert(Arc::new(LicenceState::licensed(LicenceClaims {
            sub:"entity-quota".into(), plan:"free".into(), exp,
        })));
        let body = serde_json::json!({"schema_name":"quota-note","entity_type":"note","data":{"title":"new"}});
        licence(chrono::Utc::now().timestamp() + 3600);
        request.post("/api/entities").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .json(&body).await.assert_status(StatusCode::CONFLICT);
        let seed = entity_entities::Entity::find()
            .filter(yorishiro::models::_entities::entity_entities::Column::WorkspaceId.eq(tenant.workspace_id))
            .one(&ctx.db).await.unwrap().unwrap();
        let jsonl = serde_json::to_string(&serde_json::json!({"kind":"entity", "record":entity_entities::EntityRecord::from(seed)})).unwrap();
        let import = request.post("/api/import-jobs").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .text(jsonl).await;
        import.assert_status(StatusCode::ACCEPTED);
        let id: Uuid = import.json::<serde_json::Value>()["import_job_id"].as_str().unwrap().parse().unwrap();
        crate::requests::jobs::fail_via_api(&request, &ctx, id, &tenant.api_key, &format!("/api/import-jobs/{id}")).await;
        assert_eq!(entity_entities::count(&ctx.db, tenant.workspace_id).await.unwrap(), 500);
        licence(chrono::Utc::now().timestamp() - 1);
        request.post("/api/entities").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .json(&body).await.assert_status(StatusCode::CREATED);
        let _ = ctx.shared_store.remove::<Arc<LicenceState>>();
        request.post("/api/entities").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .json(&body).await.assert_status(StatusCode::CREATED);
        // Direct write (a): no operation sets a manual entity limit.
        yorishiro::models::workspace_workspaces::ActiveModel {
            id:Set(tenant.workspace_id), max_entities:Set(Some(0)), ..Default::default()
        }.update(&ctx.db).await.unwrap();
        request.post("/api/entities").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .json(&body).await.assert_status(StatusCode::CONFLICT);
    }).await;
}

/// The full shape a caller like `ee/`'s fill-proposal confirmation depends on: a job's snapshots restore the entities they cover, and one deleted since the snapshot is counted rather than failing the rest.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one undo job must cover both a surviving entity and a deleted entity while verifying queued and completed HTTP results"
)]
async fn undo_restores_snapshotted_entities_and_counts_a_deleted_one() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let definition = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": {
                "note": { "fields": { "title": { "type": "string", "required": true } } }
            }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            setup.tenant_id,
            setup.workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");

        let survivor = entity_entities::create(
            &ctx.db,
            setup.workspace_id,
            entity_entities::CreateEntityInput {
                schema_name: "note".into(),
                entity_type: "note".into(),
                data: serde_json::json!({ "title": "before" }),
            },
            None,
        )
        .await
        .expect("create survivor");
        let doomed = entity_entities::create(
            &ctx.db,
            setup.workspace_id,
            entity_entities::CreateEntityInput {
                schema_name: "note".into(),
                entity_type: "note".into(),
                data: serde_json::json!({ "title": "also before" }),
            },
            None,
        )
        .await
        .expect("create doomed");

        let job_id = Uuid::new_v4();
        entity_entities::snapshot(&ctx.db, setup.workspace_id, survivor.id, job_id)
            .await
            .expect("snapshot survivor");
        entity_entities::snapshot(&ctx.db, setup.workspace_id, doomed.id, job_id)
            .await
            .expect("snapshot doomed");

        // Overwrite the survivor, matching what a batch job (fill-defaults, fill-proposal confirmation) does between taking the snapshot and the undo that might follow it.
        entity_entities::update(
            &ctx.db,
            setup.workspace_id,
            entity_entities::UpdateEntityInput {
                id: survivor.id,
                data: serde_json::json!({ "title": "overwritten" }),
                updated_by: None,
                expected_updated_at: None,
            },
        )
        .await
        .expect("overwrite survivor");
        entity_entities::delete(&ctx.db, setup.workspace_id, doomed.id)
            .await
            .expect("delete doomed");

        let response = request
            .post(&format!("/api/migration-jobs/{job_id}:undo"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            202,
            "response: {:?}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(body["snapshot_job_id"], job_id.to_string());
        let status_path = format!(
            "/api/migration-jobs/{}",
            body["migration_job_id"].as_str().unwrap()
        );
        let pending = request
            .get(&status_path)
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(pending.status_code(), 200);
        assert_eq!(pending.json::<serde_json::Value>()["status"], "queued");
        assert!(pending.json::<serde_json::Value>()["result"].is_null());
        let before = entity_entities::get(&ctx.db, setup.workspace_id, survivor.id)
            .await
            .unwrap();
        assert_eq!(before.data["title"], "overwritten");
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            body["migration_job_id"].as_str().unwrap().parse().unwrap(),
            &setup.api_key,
            &status_path,
        )
        .await;
        let completed = request
            .get(&status_path)
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(completed.status_code(), 200);
        let completed = completed.json::<serde_json::Value>();
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["result"]["restored"], 1);
        assert_eq!(completed["result"]["missing"], 1);

        let restored = entity_entities::get(&ctx.db, setup.workspace_id, survivor.id)
            .await
            .expect("read back survivor");
        assert_eq!(restored.data["title"], "before");
        assert_eq!(restored.schema_version, 1);
    })
    .await;
}

/// A job with no snapshots (an unknown or already-undone job id) is refused rather than reporting zero restored, so a caller can tell "nothing to undo" from "already undone".
#[tokio::test]
async fn undo_an_unknown_job_is_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let response = request
            .post(&format!("/api/migration-jobs/{}:undo", Uuid::new_v4()))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            404,
            "response: {:?}",
            response.text()
        );
    })
    .await;
}

/// JSONB containment filter on `GET /api/entities?filter=...` must return HTTP 501
/// (`BackendUnsupported`) on SQLite, because the column is `TEXT` there and the
/// JSONB `@>` operator is PostgreSQL-only.
#[tokio::test]
async fn list_entities_with_filter_returns_501_on_sqlite() {
    if !crate::require_sqlite_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;

        let definition = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": {
                "note": { "fields": { "title": { "type": "string", "required": true } } }
            }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            setup.tenant_id,
            setup.workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");

        entity_entities::create(
            &ctx.db,
            setup.workspace_id,
            entity_entities::CreateEntityInput {
                schema_name: "note".into(),
                entity_type: "note".into(),
                data: serde_json::json!({ "title": "test", "status": "active" }),
            },
            None,
        )
        .await
        .expect("create entity");

        // Query with a filter: should return 501 on SQLite.
        // The filter parameter is raw JSON; axum deserializes the raw query value
        // directly, so we pass it URL-encoded to avoid query-string parsing issues.
        let response = request
            .get("/api/entities?filter=%7B%22status%22:%22active%22%7D")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .await;
        assert_eq!(
            response.status_code(),
            501,
            "filter query on SQLite must return 501, response: {:?}",
            response.text()
        );
        let body: serde_json::Value = response.json();
        assert_eq!(
            body["error"]["code"], "backend_unsupported",
            "response must have backend_unsupported code, body: {body}"
        );
    })
    .await;
}

#[tokio::test]
async fn entity_writes_enforce_date_format_and_allow_legacy_correction() {
    use axum::http::StatusCode;
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request
            .post("/api/schemas")
            .add_header("Authorization", auth.clone())
            .json(&json!({
                "name": "calendar",
                "entity_types": { "note": { "fields": {
                    "day": { "type": "string", "format": "date", "required": true }
                } } }
            }))
            .await
            .assert_status(StatusCode::CREATED);

        let create = async |day: &str| {
            request
                .post("/api/entities")
                .add_header("Authorization", auth.clone())
                .json(&json!({ "schema_name": "calendar", "entity_type": "note", "data": { "day": day } }))
                .await
        };
        let invalid = create("not-a-date").await;
        invalid.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(invalid.json::<Value>()["error"]["details"][0]["field"], "/day");

        let created = create("2024-02-29").await;
        created.assert_status(StatusCode::CREATED);
        let body = created.json::<Value>();
        let id = body["entity_id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let path = format!("/api/entities/{id}");
        let update = async |day: &str| {
            request
                .put(&path)
                .add_header("Authorization", auth.clone())
                .json(&json!({ "data": { "day": day } }))
                .await
        };
        update("2025-02-29").await.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(request.get(&path).add_header("Authorization", auth.clone()).await.json::<Value>()["data"]["day"], "2024-02-29");

        // Direct write (a): after the fix, only an existing database can contain this invalid value.
        entity_entities::ActiveModel {
            workspace_id: Set(tenant.workspace_id),
            id: Set(id),
            data: Set(json!({ "day": "not-a-date" })),
            ..Default::default()
        }.update(&ctx.db).await.unwrap();
        let corrected = update("2025-03-01").await;
        corrected.assert_status(StatusCode::OK);
        assert_eq!(corrected.json::<Value>()["data"]["day"], "2025-03-01");
    })
    .await;
}

/// A writer that passes the `updated_at` it read is refused with a conflict when another write lands in between, and a retry with the fresh value succeeds.
#[tokio::test]
async fn entity_update_refuses_a_stale_expected_updated_at() {
    use axum::http::StatusCode;

    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": { "note": { "fields": { "title": { "type": "string" } } } }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            setup.tenant_id,
            setup.workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");

        let created = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "schema_name": "note", "entity_type": "note", "data": { "title": "first" } }))
            .await;
        created.assert_status(StatusCode::CREATED);
        let record = created.json::<serde_json::Value>();
        let id = record["entity_id"].as_str().unwrap().to_owned();
        let first_updated = record["updated_at"].as_str().unwrap().to_owned();

        let ok = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "data": { "title": "second" }, "expected_updated_at": first_updated }))
            .await;
        ok.assert_status(StatusCode::OK);
        let ok_record = ok.json::<serde_json::Value>();
        let second_updated = ok_record["updated_at"].as_str().unwrap().to_owned();
        assert_ne!(second_updated, first_updated);

        let stale = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "data": { "title": "third" }, "expected_updated_at": first_updated }))
            .await;
        stale.assert_status(StatusCode::CONFLICT);
        assert!(
            stale.text().contains("changed while it was being edited"),
            "response: {:?}",
            stale.text()
        );

        let retry = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "data": { "title": "third" }, "expected_updated_at": second_updated }))
            .await;
        retry.assert_status(StatusCode::OK);
        let no_token = request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({ "data": { "title": "fourth" } }))
            .await;
        no_token.assert_status(StatusCode::OK);

        let token = no_token.json::<serde_json::Value>()["updated_at"].clone();
        let barrier = tokio::sync::Barrier::new(2);
        let write = async |title: &str| {
            barrier.wait().await;
            request.put(&format!("/api/entities/{id}"))
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({"data":{"title":title},"expected_updated_at":token}))
                .await
        };
        let (first, second) = tokio::join!(write("racer-one"), write("racer-two"));
        let mut statuses = [first.status_code().as_u16(), second.status_code().as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "first: {}, second: {}", first.text(), second.text());
    })
    .await;
}
