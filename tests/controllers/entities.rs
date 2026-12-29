use crate::requests::boot_request;
#[cfg(feature = "enterprise")]
use sea_orm::{ColumnTrait, QueryFilter};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::{entity_entities, schema_schemas};

use crate::requests::fixtures::{TenantArgs, TestTenant};

#[tokio::test]
async fn lists_due_entities_without_data_over_rest_and_mcp() {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use crate::controllers::mcp::{call_tool, initialize, tool_result_json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema = json!({
            "name": "review",
            "entity_types": {"note": {"fields": {
                "status": {"type":"string", "enum":["pending","done"]},
                "review_on": {"type":"string", "format":"date",
                    "required_when":{"field":"status","equals":"pending"}}
            }}}
        });
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;
        let create = |data| {
            request
                .post("/api/entities")
                .add_header("Authorization", &auth)
                .json(&json!({"entity_type":"note","data":data}))
        };
        create(json!({"status":"pending"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let earlier = create(json!({"status":"pending","review_on":"2026-12-17"})).await;
        earlier.assert_status(StatusCode::CREATED);
        let on_cutoff = create(json!({"status":"pending","review_on":"2026-12-18"})).await;
        on_cutoff.assert_status(StatusCode::CREATED);
        create(json!({"status":"pending","review_on":"2026-12-19"}))
            .await
            .assert_status(StatusCode::CREATED);
        create(json!({"status":"done"}))
            .await
            .assert_status(StatusCode::CREATED);
        create(json!({"status":"done","review_on":"2026-12-18"}))
            .await
            .assert_status(StatusCode::CREATED);

        let list = || {
            request
                .get("/api/entities")
                .add_header("Authorization", &auth)
        };
        list()
            .add_query_param("due_date_field", "review_on")
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let full = list().await.json::<Vec<Value>>();
        assert_eq!(full.len(), 5);
        assert!(full.iter().all(|row| row["data"].is_object()));
        let page = list()
            .add_query_param("filter", r#"{"status":"pending"}"#)
            .add_query_param("due_date_field", "review_on")
            .add_query_param("due_on_or_before", "2026-12-18")
            .add_query_param("omit_data", true)
            .add_query_param("limit", 1)
            .add_query_param("offset", 1)
            .await;
        page.assert_status_ok();
        let page = page.json::<Vec<Value>>();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["entity_id"], earlier.json::<Value>()["entity_id"]);
        assert!(page[0].get("data").is_none());

        let session = initialize(&request).await;
        let result = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_entities",
            json!({
                "filter":{"status":"pending"}, "due_date_field":"review_on",
                "due_on_or_before":"2026-12-18", "omit_data":true
            }),
        )
        .await;
        let rows = tool_result_json(&result);
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["entity_id"], on_cutoff.json::<Value>()["entity_id"]);
        assert_eq!(rows[1], page[0]);
        assert!(rows[0].get("data").is_none());
    })
    .await;
}

#[tokio::test]
async fn entity_update_uses_its_exact_schema_version_after_a_new_version_is_created() {
    use sea_orm::EntityTrait;
    use serde_json::json;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema = |name, field_type| {
            json!({
                "name": name,
                "entity_types": {"note": {"fields": {"value": {"type": field_type}}}}
            })
        };
        crate::requests::fixtures::create_schema(&request, &auth, &schema("original", "string"))
            .await;
        let response = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type":"note","data":{"value":"before"}}),
        )
        .await;
        let id: Uuid = crate::requests::fixtures::uuid(&response["entity_id"]);
        crate::requests::fixtures::create_schema(&request, &auth, &schema("revised", "integer"))
            .await;

        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"after"}}))
            .await
            .assert_status_ok();
        let row = entity_entities::Entity::find_by_id(id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let active = schema_schemas::get_workspace_schema(&ctx.db, tenant.workspace_id)
            .await
            .unwrap();
        assert_eq!(row.schema_version, 1);
        assert_eq!(active.schema_body_id, Some(row.schema_id));
        assert_eq!(active.version, 2);
        assert_eq!(row.data["value"], "after");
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
        let body = serde_json::json!({"entity_type":"note","data":{"title":"new"}});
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
        let id: Uuid = crate::requests::fixtures::uuid(&import.json::<serde_json::Value>()["import_job_id"]);
        crate::requests::jobs::fail_via_api(&request, &ctx, id, &tenant.api_key, &format!("/api/import-jobs/{id}")).await;
        assert_eq!(entity_entities::count(&ctx.db, tenant.workspace_id).await.unwrap(), 500);
        licence(chrono::Utc::now().timestamp() - 1);
        crate::requests::fixtures::create_entity(&request, &format!("Bearer {}",tenant.api_key), &body).await;
        let _ = ctx.shared_store.remove::<Arc<LicenceState>>();
        crate::requests::fixtures::create_entity(&request, &format!("Bearer {}",tenant.api_key), &body).await;
        // Direct write (a): no operation sets a manual entity limit.
        yorishiro::models::workspace_workspaces::ActiveModel {
            id:Set(tenant.workspace_id), max_entities:Set(Some(0)), ..Default::default()
        }.update(&ctx.db).await.unwrap();
        request.post("/api/entities").add_header("Authorization", format!("Bearer {}",tenant.api_key))
            .json(&body).await.assert_status(StatusCode::CONFLICT);
    }).await;
}

/// The full shape a batch job like fill-defaults depends on: a job's snapshots restore the entities they cover, and one deleted since the snapshot is counted rather than failing the rest.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one undo job must cover both a surviving entity and a deleted entity while verifying queued and completed HTTP results"
)]
async fn undo_restores_live_entities_and_counts_a_delete_marker_as_missing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        request
            .put(&format!(
                "/api/workspaces/{}/versioning",
                setup.workspace_id
            ))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"versioning":"enabled"}))
            .await
            .assert_status_ok();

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

        let survivor = crate::requests::fixtures::insert_entity(
            &ctx.db,
            setup.workspace_id,
            "note",
            serde_json::json!({ "title": "before" }),
        )
        .await
        .expect("create survivor");
        let doomed = crate::requests::fixtures::insert_entity(
            &ctx.db,
            setup.workspace_id,
            "note",
            serde_json::json!({ "title": "also before" }),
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

        // Overwrite the survivor, matching what a batch job (fill-defaults) does between taking the snapshot and the undo that might follow it.
        entity_entities::update(
            &ctx.db,
            setup.workspace_id,
            entity_entities::UpdateEntityInput {
                provenance: None,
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
            crate::requests::fixtures::uuid(&body["migration_job_id"]),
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

#[tokio::test]
async fn rest_and_mcp_list_entities_apply_json_filter_before_pagination() {
    use serde_json::{Value, json};

    use super::mcp::{call_tool, initialize, tool_result_json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({"name":"note","entity_types":{"note":{"fields":{
                "title":{"type":"string"},
                "scores":{"type":"array","items":{"type":"object","properties":{
                    "score":{"type":"number"}
                }}},
                "groups":{"type":"array","items":{"type":"object","properties":{
                    "labels":{"type":"array","items":{"type":"string"}}
                }}},
                "number":{"type":"number"}
            }}}}),
        )
        .await;
        for (title, scores) in [
            ("oldest match", json!([{"score":2},{"score":1}])),
            ("between matches", json!([{"score":1}])),
            ("newest match", json!([{"score":1},{"score":2}])),
            ("newest row", json!([{"score":2}])),
        ] {
            crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type":"note","data":{
                    "title":title, "scores":scores, "groups":[{"labels":["a","b"]}],
                    "number":9_007_199_254_740_993_u64
                }}),
            )
            .await;
        }

        let session = initialize(&request).await;
        let matching = json!({"scores":[{"score":1.0},{"score":2},{"score":2}],
            "groups":[{"labels":["a"]}]});
        for (filter, offset, expected) in [
            (matching.clone(), 0, Some("newest match")),
            (matching.clone(), 1, Some("oldest match")),
            (matching, 2, None),
            (json!({"scores":1}), 0, None),
            (json!({"groups":[{"labels":"a"}]}), 0, None),
            (json!({"number":9_007_199_254_740_992.0}), 0, None),
        ] {
            let response = request
                .get("/api/entities")
                .add_header("Authorization", &auth)
                .add_query_param("filter", filter.to_string())
                .add_query_param("limit", 1)
                .add_query_param("offset", offset)
                .await;
            response.assert_status_ok();
            let records: Value = response.json();
            let mcp = call_tool(
                &request,
                &session,
                &setup.api_key,
                "list_entities",
                json!({
                    "filter":filter,"limit":1,"offset":offset
                }),
            )
            .await;
            assert_eq!(records, tool_result_json(&mcp), "filter {filter}");
            let titles: Vec<_> = records
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["data"]["title"].as_str().unwrap())
                .collect();
            assert_eq!(
                titles,
                expected.as_slice(),
                "filter {filter}, offset {offset}"
            );
        }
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
        crate::requests::fixtures::create_schema(
            &request,
            &auth.clone(),
            &json!({
                "name": "calendar",
                "entity_types": { "note": { "fields": {
                    "day": { "type": "string", "format": "date", "required": true }
                } } }
            }),
        )
        .await;

        let create = async |day: &str| {
            request
                .post("/api/entities")
                .add_header("Authorization", auth.clone())
                .json(&json!({ "entity_type": "note", "data": { "day": day } }))
                .await
        };
        let invalid = create("not-a-date").await;
        invalid.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            invalid.json::<Value>()["error"]["details"][0]["field"],
            "/day"
        );

        let created = create("2024-02-29").await;
        created.assert_status(StatusCode::CREATED);
        let body = created.json::<Value>();
        let id = crate::requests::fixtures::uuid(&body["entity_id"]);
        assert_eq!(id.get_version_num(), 4);
        let path = format!("/api/entities/{id}");
        let update = async |day: &str| {
            request
                .put(&path)
                .add_header("Authorization", auth.clone())
                .json(&json!({ "data": { "day": day } }))
                .await
        };
        update("2025-02-29")
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            request
                .get(&path)
                .add_header("Authorization", auth.clone())
                .await
                .json::<Value>()["data"]["day"],
            "2024-02-29"
        );

        // Direct write (a): after the fix, only an existing database can contain this invalid value.
        entity_entities::ActiveModel {
            workspace_id: Set(tenant.workspace_id),
            id: Set(id),
            data: Set(json!({ "day": "not-a-date" })),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();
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

        let record = crate::requests::fixtures::create_entity(&request, &format!("Bearer {}", setup.api_key), &serde_json::json!({ "entity_type": "note", "data": { "title": "first" } })).await;
        let id = record["entity_id"].as_str().unwrap().to_owned();
        let first_updated = record["updated_at"].as_str().unwrap().to_owned();

        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"data":{"title":"typo"},"expect_updated_at":first_updated}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);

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

#[tokio::test]
async fn sqlite_write_contention_is_a_retryable_service_unavailable() {
    use axum::http::StatusCode;
    use sea_orm::sqlx::{Connection, sqlite::SqliteConnection};
    use serde_json::json;

    boot_request::<App, _, _>(|request, ctx| async move {
        if ctx.db.get_database_backend() != sea_orm::DatabaseBackend::Sqlite {
            return;
        }
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}}),
        )
        .await;
        let mut blocker = SqliteConnection::connect(&ctx.config.database.uri)
            .await
            .unwrap();
        sea_orm::sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut blocker)
            .await
            .unwrap();
        let response = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"title":"x"}}))
            .await;
        response.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.json::<serde_json::Value>()["error"]["code"],
            "backend_unavailable"
        );
        sea_orm::sqlx::query("ROLLBACK")
            .execute(&mut blocker)
            .await
            .unwrap();
        blocker.close().await.unwrap();
    })
    .await;
}

#[test]
fn a_cached_validator_follows_the_definition_it_was_built_from() {
    use yorishiro::models::schema_schemas::metaschema::EntityTypeDef;
    let definition = |max_length: u64| -> EntityTypeDef {
        serde_json::from_value(
            serde_json::json!({"fields":{"title":{"type":"string","maxLength":max_length}}}),
        )
        .unwrap()
    };
    let data = serde_json::json!({"title":"abcde"});
    assert!(entity_entities::validate_data(&definition(3), &data).is_err());
    assert!(entity_entities::validate_data(&definition(10), &data).is_ok());
    assert!(entity_entities::validate_data(&definition(3), &data).is_err());
}

#[tokio::test]
async fn update_keeps_stored_undeclared_keys_but_rejects_new_ones() {
    use axum::http::StatusCode;
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, sea_query::Expr};
    use serde_json::json;
    use yorishiro::models::_entities::entity_entities::{Column, Entity};

    boot_request::<App, _, _>(|request, ctx| async move {
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        let definition = serde_json::from_value(json!({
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
        let id = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({ "entity_type": "note", "data": { "title": "first" } }),
        )
        .await["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Direct write: the API cannot create the stored data of an older schema, which is what this case needs.
        Entity::update_many()
            .col_expr(
                Column::Data,
                Expr::value(json!({ "title": "first", "legacy": 1 })),
            )
            .filter(Column::Id.eq(id.parse::<Uuid>().unwrap()))
            .exec(&ctx.db)
            .await
            .unwrap();
        let update = |data: serde_json::Value| {
            request
                .put(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .json(&json!({ "data": data }))
        };
        update(json!({ "title": "second", "legacy": 1 }))
            .await
            .assert_status_ok();
        update(json!({ "title": "third", "legacy": 1, "other": 2 }))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
async fn a_bulk_patch_writes_every_selected_record() {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema = json!({"name":"bulk","entity_types":{"note":{"fields":{"title":{"type":"string"},"tag":{"type":"string"}}}}});
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;
        let mut ids = Vec::new();
        for title in ["a", "b", "c"] {
            let created = crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":title}})).await;
            ids.push(
                created["entity_id"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            );
        }

        let patched = request
            .patch("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_ids":[ids[0], ids[1]], "patch":{"tag":"by-id"}}))
            .await;
        patched.assert_status_ok();
        assert_eq!(patched.json::<Value>()["updated"], 2);

        // The filter is applied by the backend: in SQL on PostgreSQL, in Rust on SQLite.
        let filtered = request
            .patch("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note", "filter": json!({"title":"c"}).to_string(), "patch":{"tag":"by-filter"}}))
            .await;
        filtered.assert_status_ok();
        assert_eq!(filtered.json::<Value>()["updated"], 1);

        for (id, tag) in [(&ids[0], "by-id"), (&ids[1], "by-id"), (&ids[2], "by-filter")] {
            let got = request
                .get(&format!("/api/entities/{id}"))
                .add_header("Authorization", &auth)
                .await;
            assert_eq!(got.json::<Value>()["data"]["tag"], tag);
        }

        // A misspelled selector is refused rather than becoming an unscoped write.
        let misspelled = request
            .patch("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_id": ids[0], "patch":{"tag":"typo"}}))
            .await;
        assert_eq!(
            misspelled.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            misspelled.text()
        );

        // A patch the schema rejects writes nothing.
        let rejected = request
            .patch("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note", "patch":{"title":42}}))
            .await;
        assert_eq!(
            rejected.status_code(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            rejected.text()
        );
        let got = request
            .get(&format!("/api/entities/{}", ids[0]))
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(got.json::<Value>()["data"]["tag"], "by-id");
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one workspace is read in pages, in both orders, with a filter and with bad cursors"
)]
async fn list_entity_page_reads_in_cursor_order_with_an_optional_total() {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "status": { "type": "string" }
                } } }
            }),
        )
        .await;
        let mut ids = Vec::new();
        for (index, status) in ["active", "archived", "active", "archived", "active"]
            .into_iter()
            .enumerate()
        {
            let created = crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &json!({
                    "entity_type": "note",
                    "data": {"title": format!("note {index}"), "status": status}
                }),
            )
            .await;
            ids.push(created["entity_id"].as_str().unwrap().to_owned());
        }
        let titles_of = |page: &Value| -> Vec<String> {
            page["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["data"]["title"].as_str().unwrap().to_owned())
                .collect()
        };
        let get = |query: String| {
            let request = &request;
            let auth = &auth;
            async move {
                request
                    .get(&format!("/api/entities/page?{query}"))
                    .add_header("Authorization", auth)
                    .await
            }
        };

        // Newest first by default, two at a time, with the total on request.
        let first = get("limit=2&include_total=true".into()).await;
        first.assert_status_ok();
        let first: Value = first.json();
        assert_eq!(titles_of(&first), ["note 4", "note 3"]);
        assert_eq!(first["total_count"], 5, "{first}");
        let mut cursor = first["next_cursor"]
            .as_str()
            .expect("more pages")
            .to_owned();
        let mut seen = titles_of(&first);
        loop {
            let page = get(format!("limit=2&cursor={cursor}")).await;
            page.assert_status_ok();
            let page: Value = page.json();
            assert!(
                page["total_count"].is_null(),
                "no total unless asked: {page}"
            );
            seen.extend(titles_of(&page));
            match page["next_cursor"].as_str() {
                Some(next) => next.clone_into(&mut cursor),
                None => break,
            }
        }
        assert_eq!(
            seen,
            ["note 4", "note 3", "note 2", "note 1", "note 0"],
            "every entity once, in order"
        );

        // Oldest first.
        let ascending = get("order=asc&limit=3".into()).await;
        let ascending: Value = ascending.json();
        assert_eq!(titles_of(&ascending), ["note 0", "note 1", "note 2"]);

        // The filter narrows both the pages and the total.
        let active =
            get("filter=%7B%22status%22%3A%22active%22%7D&limit=2&include_total=true".into()).await;
        let active: Value = active.json();
        assert_eq!(titles_of(&active), ["note 4", "note 2"]);
        assert_eq!(active["total_count"], 3, "{active}");
        let rest = get(format!(
            "filter=%7B%22status%22%3A%22active%22%7D&limit=2&cursor={}",
            active["next_cursor"].as_str().unwrap()
        ))
        .await;
        let rest: Value = rest.json();
        assert_eq!(titles_of(&rest), ["note 0"]);
        assert!(rest["next_cursor"].is_null(), "{rest}");

        // Sorting by update time follows an edit, in the plain listing as well.
        request
            .put(&format!("/api/entities/{}", ids[0]))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "note 0", "status": "archived"}}))
            .await
            .assert_status_ok();
        let updated = request
            .get("/api/entities?order_by=updated_at&order=desc&limit=1")
            .add_header("Authorization", &auth)
            .await;
        updated.assert_status_ok();
        assert_eq!(updated.json::<Value>()[0]["data"]["title"], "note 0");

        // A cursor belongs to the order that issued it, and a made-up one is refused.
        let wrong_order = get(format!(
            "limit=2&order=asc&cursor={}",
            first["next_cursor"].as_str().unwrap()
        ))
        .await;
        wrong_order.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        get("cursor=not-a-cursor".into())
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one request mixes written, rejected and missing records, then reads each back"
)]
async fn patch_each_entity_writes_every_record_it_can_and_reports_the_rest() {
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({
                "name": "note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "count": { "type": "integer" }
                } } }
            }),
        )
        .await;
        let mut ids = Vec::new();
        for title in ["a", "b", "c"] {
            let created = crate::requests::fixtures::create_entity(
                &request,
                &auth,
                &json!({"entity_type": "note", "data": {"title": title}}),
            )
            .await;
            ids.push(created["entity_id"].as_str().unwrap().to_owned());
        }
        let missing = Uuid::new_v4().to_string();
        let patched = request
            .post("/api/entities/patches")
            .add_header("Authorization", &auth)
            .json(&json!({"patches": [
                {"entity_id": ids[0], "patch": {"count": 1}},
                {"entity_id": ids[1], "patch": {"count": "not a number"}},
                {"entity_id": missing, "patch": {"count": 3}},
                {"entity_id": ids[2], "patch": {"count": 4}}
            ]}))
            .await;
        patched.assert_status_ok();
        let patched: Value = patched.json();
        assert_eq!(patched["updated"], 2, "{patched}");
        assert_eq!(patched["failed"], 2, "{patched}");
        let results = patched["results"].as_array().unwrap();
        let outcome: Vec<(&str, bool)> = results
            .iter()
            .map(|r| {
                (
                    r["entity_id"].as_str().unwrap(),
                    r["updated"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            outcome,
            [
                (ids[0].as_str(), true),
                (ids[1].as_str(), false),
                (missing.as_str(), false),
                (ids[2].as_str(), true)
            ],
            "results keep the order sent"
        );
        assert!(results[0]["error"].is_null(), "{patched}");
        assert!(results[1]["error"]["code"].is_string(), "{patched}");
        assert_eq!(results[2]["error"]["code"], "not_found", "{patched}");

        let count_of = |id: String| {
            let request = &request;
            let auth = &auth;
            async move {
                request
                    .get(&format!("/api/entities/{id}"))
                    .add_header("Authorization", auth)
                    .await
                    .json::<Value>()["data"]["count"]
                    .clone()
            }
        };
        assert_eq!(count_of(ids[0].clone()).await, 1);
        assert!(
            count_of(ids[1].clone()).await.is_null(),
            "a rejected patch changes nothing"
        );
        assert_eq!(count_of(ids[2].clone()).await, 4);

        // A missing record at the front is reported on its own, and the next one is still written.
        let leading = request
            .post("/api/entities/patches")
            .add_header("Authorization", &auth)
            .json(&json!({"patches": [
                {"entity_id": Uuid::new_v4(), "patch": {"count": 5}},
                {"entity_id": ids[0], "patch": {"count": 6}}
            ]}))
            .await;
        leading.assert_status_ok();
        let leading: Value = leading.json();
        assert_eq!(
            (leading["updated"].as_u64(), leading["failed"].as_u64()),
            (Some(1), Some(1)),
            "{leading}"
        );
        assert_eq!(count_of(ids[0].clone()).await, 6);

        for bad in [
            json!({"patches": []}),
            json!({"patches": [
                {"entity_id": ids[0], "patch": {"count": 1}},
                {"entity_id": ids[0], "patch": {"count": 2}}
            ]}),
        ] {
            request
                .post("/api/entities/patches")
                .add_header("Authorization", &auth)
                .json(&bad)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    })
    .await;
}

/// With the workspace inferred, `GetWorkspace` alone must not tell an existing record from a missing one.
#[tokio::test]
async fn a_record_the_caller_may_not_read_is_indistinguishable_from_a_missing_one() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::iam::policy::Action;

    use crate::requests::fixtures::{
        create_iam_reader, create_member, create_policy, issue_tenant_key, policy_document,
        rest_create_workspace,
    };

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({"name": "note", "entity_types": {"note": {"fields": {
                    "title": {"type": "string"}
                }}}, "relation_types": {"links": {"source": "note", "target": "note"}}}),
        )
        .await;
        let created = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type": "note", "data": {"title": "a"}}),
        )
        .await;
        let id: Uuid = crate::requests::fixtures::uuid(&created["entity_id"]);
        // A key of a tenant with one workspace has it selected, so nothing would be inferred.
        rest_create_workspace(&request, &tenant.api_key).await;

        let looker = create_member(&request, &ctx, tenant.tenant_id, "looker").await;
        let policy = create_policy(
            &request,
            &auth,
            "get-workspace",
            &policy_document(
                "Allow",
                &[&Action::GetWorkspace.qualified()],
                &["*".to_owned()],
            ),
        )
        .await;
        request
            .put(&format!("/api/users/{}/policies/{policy}", looker.id))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let looker = issue_tenant_key(&ctx, tenant.tenant_id, looker.id).await;
        let reader = create_iam_reader(&request, &ctx, tenant.tenant_id).await;
        let reader = issue_tenant_key(&ctx, tenant.tenant_id, reader).await;

        for (key, entity, expected) in [
            (&looker, id, StatusCode::NOT_FOUND),
            (&looker, Uuid::new_v4(), StatusCode::NOT_FOUND),
            (&reader, id, StatusCode::FORBIDDEN),
        ] {
            let auth = format!("Bearer {key}");
            let patched = request
                .post("/api/entities/patches")
                .add_header("Authorization", &auth)
                .json(&json!({"patches": [{"entity_id": entity, "patch": {"title": "b"}}]}))
                .await;
            assert_eq!(patched.status_code(), expected, "patches {entity}");
            let related = request
                .post("/api/relations")
                .add_header("Authorization", &auth)
                .json(&json!({"source_id": entity, "target_id": entity, "relation_type": "links"}))
                .await;
            assert_eq!(related.status_code(), expected, "relation from {entity}");
            // A reader may recall, so only the caller who may not read is refused.
            if expected == StatusCode::NOT_FOUND {
                let recalled = request
                    .get(&format!("/api/entities/{entity}/recall"))
                    .add_header("Authorization", &auth)
                    .await;
                assert_eq!(recalled.status_code(), expected, "recall {entity}");
            }
        }
    })
    .await;
}

/// A record's authority rises only with a new check, and a draft summary is told what it would drop.
#[tokio::test]
async fn provenance_rises_only_with_a_check_and_a_draft_names_what_it_drops() {
    use serde_json::{Value, json};

    boot_request::<App, _, _>(|request, ctx| async move {
        use crate::requests::fixtures;
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default())
            .await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let created = fixtures::create_entity(
            &request,
            &auth,
            &json!({
                "entity_type": "note",
                "data": {"title": "only on weekdays, until Friday"},
                "provenance": {"origin_kind": "decided", "usable_scope": "this team"}
            }),
        )
        .await;
        assert_eq!(created["provenance"]["authority"], "unverified");
        assert_eq!(created["provenance"]["permitted_use"], "open_only");
        assert_eq!(created["precedent"], false);
        let path = format!("/api/entities/{}", created["entity_id"].as_str().unwrap());
        let replace = |provenance: Value| {
            let request = &request;
            let auth = &auth;
            let path = &path;
            async move {
                request
                    .put(path)
                    .add_header("Authorization", auth)
                    .json(&json!({"data": {"title": "weekdays"}, "provenance": provenance}))
                    .await
            }
        };

        let draft = request
            .post(&format!("{path}/thinning"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "weekdays"}, "provenance": {"origin_kind": "decided"}}))
            .await
            .json::<Value>();
        assert_eq!(draft["shortened"], json!(["data.title"]), "{draft}");
        assert_eq!(draft["lost"], json!(["provenance.usable_scope"]), "{draft}");

        let retyped = request
            .post(&format!("{path}/thinning"))
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": 1}}))
            .await
            .json::<Value>();
        assert_eq!(retyped["changed"], json!(["data.title"]), "{retyped}");

        replace(json!({"origin_kind": "decided", "authority": "agreed"}))
            .await
            .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        let check = |quote: &str| {
            json!({"by": "owner", "compared_with": "the request", "at": "2026-01-01T00:00:00Z", "scope": "all", "quote": quote})
        };
        replace(json!({"origin_kind": "decided", "permitted_use": "apply"}))
            .await
            .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        replace(json!({"origin_kind": "decided", "checks": [check("weekends")]}))
            .await
            .assert_status(axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        let checked = json!({"origin_kind": "decided", "authority": "agreed", "permitted_use": "apply", "checks": [check("weekdays")]});
        let agreed = replace(checked).await.json::<Value>();
        assert_eq!(agreed["precedent"], true, "{agreed}");
        assert_eq!(agreed["lapsed_quotes"], json!([]), "{agreed}");

        let rewritten = request
            .put(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"data": {"title": "every day"}}))
            .await
            .json::<Value>();
        assert_eq!(rewritten["lapsed_quotes"], json!(["weekdays"]), "{rewritten}");
        let listed = request
            .get("/api/entities?omit_data=true")
            .add_header("Authorization", &auth)
            .await;
        listed.assert_status_ok();
        let listed = listed.json::<Value>();
        let row = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["entity_id"] == created["entity_id"])
            .unwrap_or_else(|| panic!("the record is listed: {listed}"));
        assert_eq!(row["precedent"], true, "{row}");
        assert!(row.get("lapsed_quotes").is_none(), "{row}");
    })
    .await;
}
