use sea_orm::EntityTrait;
use uuid::Uuid;

use crate::requests::boot_request;
use crate::requests::jobs::{finish_job, finish_via_api};

async fn embedding_dispatches(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
    entity_id: Uuid,
) -> usize {
    use loco_rs::bgworker::BackgroundWorker;
    use sea_orm::{ColumnTrait, QueryFilter};
    use yorishiro::models::_entities::queue_job_dispatch_outbox::{Column, Entity};
    use yorishiro::workers::embedding_sync::EmbeddingSyncWorker;

    let id = entity_id.to_string();
    Entity::find()
        .filter(Column::WorkspaceId.eq(workspace_id))
        .filter(Column::WorkerName.eq(EmbeddingSyncWorker::class_name()))
        .all(&ctx.db)
        .await
        .unwrap()
        .into_iter()
        .filter(|row| row.payload["entity_id"] == id)
        .count()
}

#[tokio::test]
async fn undo_does_not_restore_an_edit_made_after_a_fill_migrated_the_entity() {
    fill_does_not_snapshot_unmodified_entities(false).await;
}

#[tokio::test]
async fn fill_does_not_overwrite_an_edit_after_reading_the_entity() {
    fill_does_not_snapshot_unmodified_entities(true).await;
}

#[expect(
    clippy::future_not_send,
    reason = "the request harness runs on the current thread"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one setup covers both the concurrent edit and the edit made after migration"
)]
async fn fill_does_not_snapshot_unmodified_entities(edit_during_fill: bool) {
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use yorishiro::models::{entity_entities, schema_schemas};

    use crate::requests::fixtures::{TenantArgs, TestTenant};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let schema = |fields| {
            serde_json::from_value(json!({
                "name": "note",
                "entity_types": {"note": {"fields": fields}}
            }))
            .unwrap()
        };
        let fields = json!({"title": {"type": "string", "required": true}});
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(fields.clone()),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let entity = entity_entities::create(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: json!({"title": "before"}),
            },
            None,
        )
        .await
        .unwrap();
        let mut fields = fields;
        fields["rank"] = if edit_during_fill {
            json!({"type": "integer", "required": true, "default": 7})
        } else {
            json!({"type": "integer"})
        };
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(fields),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();

        if edit_during_fill {
            install_edit_before_snapshot(&ctx.db).await;
        }

        let response = request
            .post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", &auth)
            .await;
        response.assert_status(StatusCode::ACCEPTED);
        let fill_id = response.json::<Value>()["migration_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        finish_via_api(
            &request,
            &ctx,
            fill_id,
            &tenant.api_key,
            &format!("/api/migration-jobs/{fill_id}"),
        )
        .await;

        let entity_path = format!("/api/entities/{}", entity.id);
        let edited = json!({"title": "manual edit"});
        if !edit_during_fill {
            request
                .put(&entity_path)
                .add_header("Authorization", &auth)
                .json(&json!({"data": edited}))
                .await
                .assert_status_ok();
        }
        let response = request
            .get(&entity_path)
            .add_header("Authorization", &auth)
            .await;
        assert_eq!(response.json::<Value>()["data"], edited);
        let undo = request
            .post(&format!("/api/migration-jobs/{fill_id}:undo"))
            .add_header("Authorization", &auth)
            .await;
        if edit_during_fill {
            // The entity changed between reading and snapshotting, so nothing was written or snapshotted.
            undo.assert_status(StatusCode::NOT_FOUND);
        } else {
            // The fill migrated the entity and snapshotted it, but the later edit must not be overwritten.
            undo.assert_status(StatusCode::ACCEPTED);
            let undo_id = undo.json::<Value>()["migration_job_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let undo_path = format!("/api/migration-jobs/{undo_id}");
            finish_via_api(&request, &ctx, undo_id, &tenant.api_key, &undo_path).await;
            let report = request
                .get(&undo_path)
                .add_header("Authorization", &auth)
                .await
                .json::<Value>();
            assert_eq!(report["result"]["changed_since_job"], 1);
            let response = request
                .get(&entity_path)
                .add_header("Authorization", &auth)
                .await;
            assert_eq!(response.json::<Value>()["data"], edited);
        }
    })
    .await;
}

async fn install_edit_before_snapshot(db: &sea_orm::DatabaseConnection) {
    use sea_orm::{ConnectionTrait, DbBackend};

    // Apply an intervening update after fill has loaded its candidates.
    let edit = "UPDATE entity_entities SET data = '{\"title\":\"manual edit\"}',
        embedding_sync_token = 'edited' WHERE id = NEW.entity_id;";
    let trigger = if db.get_database_backend() == DbBackend::Postgres {
        format!(
            "CREATE FUNCTION simulate_edit() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN {edit} RETURN NEW; END; $$;
             CREATE TRIGGER simulate_edit BEFORE INSERT ON entity_snapshots
                FOR EACH ROW EXECUTE FUNCTION simulate_edit();"
        )
    } else {
        format!("CREATE TRIGGER simulate_edit BEFORE INSERT ON entity_snapshots BEGIN {edit} END;")
    };
    db.execute_unprepared(&trigger).await.unwrap();
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one migration history verifies fill and undo before testing queued credential and IAM changes through REST and MCP without modifying the entity"
)]
async fn rest_fill_defaults_waits_for_a_loco_worker() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::{entity_entities, schema_schemas};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let crate::requests::fixtures::TestTenant { tenant_id: tenant, workspace_id: workspace, api_key: key, owner_id,  } = crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default(),
        ).await;
        let iam_key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant, owner_id).await;
        request.put(&format!("/api/workspaces/{workspace}/versioning"))
            .add_header("Authorization", format!("Bearer {key}"))
            .json(&json!({"versioning":"enabled"})).await.assert_status_ok();
        let mut entity_id = None;
        let mut marker_id = None;
        let when_before = json!({"field": "title", "equals": "before"});
        let child_fields = json!({"level": {"type": "integer", "required": true, "default": 3}});
        let v2_fields = json!({"title": {"type": "string", "required": true}, "rank": {"type": "integer", "required": true, "default": 7},
            "ack": {"type": "boolean", "required_when": when_before},
            "details": {"type": "object", "required_when": when_before, "default": {}, "properties": child_fields},
            "steps": {"type": "array", "required_when": when_before, "default": [{}], "items": {"type": "object", "properties": child_fields}}
        });
        for (version, fields) in [json!({"title": {"type": "string", "required": true}}),
            v2_fields.clone()]
            .into_iter().enumerate()
        {
            schema_schemas::create_schema(&ctx.db, tenant, workspace,
                serde_json::from_value(json!({"name": "note", "entity_types": {"note": {"fields": fields}}})).unwrap(),
                schema_schemas::SchemaOrigin::Inherit).await.unwrap();
            if version == 0 {
                entity_id = Some(entity_entities::create(&ctx.db, workspace, entity_entities::CreateEntityInput {
                    provenance: None,
                    entity_type: "note".into(), data: json!({"title": "before"}),
                }, None).await.unwrap().id);
                let removed = entity_entities::create(&ctx.db, workspace, entity_entities::CreateEntityInput {
                    provenance: None,
                    entity_type: "note".into(), data: json!({"title": "deleted"}),
                }, None).await.unwrap().id;
                entity_entities::delete(&ctx.db, workspace, removed).await.unwrap();
                marker_id = Some(removed);
            }
        }
        let response = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {key}")).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED, "{}", response.text());
        let id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let entity_id = entity_id.unwrap();
        let before = entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap();
        assert_eq!(before.data, json!({"title": "before"}));
        assert_eq!(entity_entities::migration_dry_run(&ctx.db, workspace).await.unwrap().needs_values, 1);
        finish_via_api(&request, &ctx, id, &key, &format!("/api/migration-jobs/{id}")).await;
        let after = entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap();
        assert_eq!(after.data, json!({"title": "before", "rank": 7, "ack": false, "details": {"level": 3}, "steps": [{"level": 3}]}));
        // The filled field comes from the active definition, so the entity moves to it.
        assert_eq!(after.schema_version, before.schema_version + 1);
        assert!(entity_entities::drift(&ctx.db, workspace, entity_id).await.unwrap().missing_fields.is_empty());
        let report = entity_entities::migration_dry_run(&ctx.db, workspace).await.unwrap();
        assert_eq!(report.needs_values, 0);
        assert_eq!(report.current, 1);
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 1);
        assert_eq!(embedding_dispatches(&ctx, workspace, marker_id.unwrap()).await, 0);
        let filled = request.get(&format!("/api/migration-jobs/{id}"))
            .add_header("Authorization", format!("Bearer {key}")).await;
        filled.assert_status_ok();
        assert_eq!(filled.json::<serde_json::Value>()["result"]["entities_updated"], 1);
        assert_eq!(filled.json::<serde_json::Value>()["result"]["fields_filled"], 6);
        let response = request.post(&format!("/api/migration-jobs/{id}:undo"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let undo_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        finish_via_api(&request, &ctx, undo_id, &key, &format!("/api/migration-jobs/{undo_id}")).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 2);
        assert_eq!(entity_entities::migration_dry_run(&ctx.db, workspace).await.unwrap().needs_values, 1);
        assert_eq!(entity_entities::drift(&ctx.db, workspace, entity_id).await.unwrap().missing_fields.len(), 4);

        let refill = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {key}")).await;
        refill.assert_status(StatusCode::ACCEPTED);
        let refill_id = refill.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let refill_path = format!("/api/migration-jobs/{refill_id}");
        finish_via_api(&request, &ctx, refill_id, &key, &refill_path).await;
        let result = request.get(&refill_path).add_header("Authorization", format!("Bearer {key}")).await;
        assert!(result.json::<serde_json::Value>()["result"].get("undo_tokens").is_none());
        entity_entities::update(&ctx.db, workspace, entity_entities::UpdateEntityInput {
            provenance: None,
            id: entity_id, data: json!({"title": "later edit", "rank": 7}), updated_by: None, expected_updated_at: None,
        }).await.unwrap();
        let undo = request.post(&format!("{refill_path}:undo")).add_header("Authorization", format!("Bearer {key}")).await;
        undo.assert_status(StatusCode::ACCEPTED);
        let undo_id = undo.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let undo_path = format!("/api/migration-jobs/{undo_id}");
        finish_via_api(&request, &ctx, undo_id, &key, &undo_path).await;
        let result = request.get(&undo_path).add_header("Authorization", format!("Bearer {key}")).await;
        assert_eq!(result.json::<serde_json::Value>()["result"]["changed_since_job"], 1);
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, json!({"title": "later edit", "rank": 7}));
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 3);
        let reset = after.data;
        entity_entities::update(&ctx.db, workspace, entity_entities::UpdateEntityInput {
            provenance: None,
            id: entity_id, data: reset.clone(), updated_by: None, expected_updated_at: None,
        }).await.unwrap();
        // A third version with one more required default, so the denied and attributed fills below have work to do.
        let mut v3_fields = v2_fields;
        v3_fields["note"] = json!({"type": "string", "required": true, "default": "later"});
        schema_schemas::create_schema(&ctx.db, tenant, workspace,
            serde_json::from_value(json!({"name": "note", "entity_types": {"note": {"fields": v3_fields}}})).unwrap(),
            schema_schemas::SchemaOrigin::Inherit).await.unwrap();
        let mut after_v3 = reset.clone();
        after_v3["note"] = json!("later");

        let revoked = crate::requests::fixtures::create_key(
            &ctx.db, workspace, Some(owner_id),
        ).await.unwrap();
        let response = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", revoked.plaintext)).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let denied_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        request.delete(&format!("/api/access-keys/{}", revoked.id))
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        finish_job(&ctx, denied_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{denied_id}")))).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, reset);

        let member = crate::requests::fixtures::create_member(&request, &ctx, tenant, "queued-member").await;
        let document = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["migration:FillEntityDefaults"],
            "Resource":[format!("yrn:workspace:{}:{}", tenant, workspace)]}]});
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .json(&json!({"name":"queued-fill","document":document})).await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
        request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let attributed = crate::requests::fixtures::create_key(
            &ctx.db, workspace, Some(member.id),
        ).await.unwrap();
        let response = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", attributed.plaintext)).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let downgraded_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        finish_job(&ctx, downgraded_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{downgraded_id}")))).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, reset);
        assert!(yorishiro::models::access_keys::Entity::find_by_id(attributed.id).one(&ctx.db).await.unwrap().is_some());
        request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let pending = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", attributed.plaintext)).await;
        pending.assert_status(StatusCode::ACCEPTED);
        let pending_id = pending.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let mut deny = document.clone();
        deny["Statement"][0]["Effect"] = json!("Deny");
        crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &deny).await;
        finish_job(&ctx, pending_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{pending_id}")))).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, reset);
        crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &document).await;
        let failed = request.get(&format!("/api/migration-jobs/{downgraded_id}"))
            .add_header("Authorization", format!("Bearer {key}")).await;
        assert_eq!(failed.status_code(), StatusCode::OK);
        assert_eq!(failed.json::<serde_json::Value>()["status"], "failed");

        let departing = crate::requests::fixtures::create_member(&request, &ctx, tenant, "departing-member").await;
        request.put(&format!("/api/users/{}/policies/{policy_id}", departing.id))
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let removed = crate::requests::fixtures::create_key(
            &ctx.db, workspace, Some(departing.id),
        ).await.unwrap();
        let response = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", removed.plaintext)).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let removed_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        // Removing a member from a tenant means deleting the user: its keys are revoked and the queued job is refused.
        request.delete(&format!("/api/users/{}", departing.id))
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        assert!(yorishiro::models::access_keys::Entity::find_by_id(removed.id).one(&ctx.db).await.unwrap().expect("revoked grant history retained").revoked_at.is_some());
        let rejected = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", removed.plaintext)).await;
        assert_eq!(rejected.status_code(), StatusCode::UNAUTHORIZED);
        finish_job(&ctx, removed_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{removed_id}")))).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, reset);

        let attributed = crate::requests::fixtures::create_key(
            &ctx.db, workspace, Some(member.id),
        ).await.unwrap();
        let response = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {}", attributed.plaintext)).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let filled_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        finish_via_api(&request, &ctx, filled_id, &key, &format!("/api/migration-jobs/{filled_id}")).await;
        let revoked = crate::requests::fixtures::create_key(
            &ctx.db, workspace, Some(owner_id),
        ).await.unwrap();
        let response = request.post(&format!("/api/migration-jobs/{filled_id}:undo"))
            .add_header("Authorization", format!("Bearer {}", revoked.plaintext)).await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let denied_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        request.delete(&format!("/api/access-keys/{}", revoked.id))
            .add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        finish_job(&ctx, denied_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{denied_id}")))).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after_v3);
        let undo_document = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["migration:UndoMigrationJob"],
            "Resource":[format!("yrn:workspace:{}:{}", tenant, workspace)]}]});
        request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let session = crate::controllers::mcp::initialize(&request).await;
        for explicit_deny in [false, true] {
            crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &undo_document).await;
            request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            let undo_id: Uuid = if explicit_deny {
                let queued = crate::controllers::mcp::call_tool(&request, &session, &attributed.plaintext,
                    "undo_migration_job", json!({"migration_job_id":filled_id})).await;
                assert_ne!(queued["result"]["isError"], true, "{queued}");
                let queued: serde_json::Value = serde_json::from_str(queued["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
                queued["migration_job_id"].as_str().unwrap().parse().unwrap()
            } else {
                let queued = request.post(&format!("/api/migration-jobs/{filled_id}:undo"))
                    .add_header("Authorization", format!("Bearer {}", attributed.plaintext)).await;
                queued.assert_status(StatusCode::ACCEPTED);
                queued.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap()
            };
            request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                .await.assert_status(StatusCode::NO_CONTENT);
            if explicit_deny {
                let mut deny = undo_document.clone();
                deny["Statement"][0]["Effect"] = json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &deny).await;
                request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
            finish_job(&ctx, undo_id, "failed", Some((&request, &key, &format!("/api/migration-jobs/{undo_id}")))).await;
            assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after_v3);
        }
        for explicit_deny in [false, true] {
            let document = json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["workspace:ReindexWorkspace"],
                "Resource":[format!("yrn:workspace:{}:{}", tenant, workspace)]}]});
            crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &document).await;
            let id: Uuid = if explicit_deny {
                let queued = crate::controllers::mcp::call_tool(&request, &session, &attributed.plaintext,
                    "reindex_workspace", json!({})).await;
                assert_ne!(queued["result"]["isError"], true, "{queued}");
                let queued: serde_json::Value = serde_json::from_str(queued["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
                queued["migration_job_id"].as_str().unwrap().parse().unwrap()
            } else {
                let queued = request.post("/api/migration-jobs/reindex")
                    .add_header("Authorization", format!("Bearer {}", attributed.plaintext)).await;
                queued.assert_status(StatusCode::ACCEPTED);
                queued.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap()
            };
            let before_workspace = yorishiro::models::workspace_workspaces::Entity::find_by_id(workspace).one(&ctx.db).await.unwrap().unwrap();
            if explicit_deny {
                let mut deny = document;
                deny["Statement"][0]["Effect"] = json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {iam_key}"), &policy_id, &deny).await;
            } else {
                request.delete(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
            finish_job(&ctx, id, "failed", None).await;
            let lifecycle = yorishiro::models::queue_job_lifecycles::Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
            let expected = if explicit_deny {
                "IAM policy explicitly denies workspace:ReindexWorkspace"
            } else {
                "no IAM policy allows workspace:ReindexWorkspace"
            };
            assert!(
                lifecycle.error.as_deref().is_some_and(|error| error.contains(expected)),
                "{lifecycle:?}"
            );
            let after_workspace = yorishiro::models::workspace_workspaces::Entity::find_by_id(workspace).one(&ctx.db).await.unwrap().unwrap();
            assert_eq!(before_workspace.embedding_revision, after_workspace.embedding_revision);
            assert_eq!(before_workspace.embedding_reindexing, after_workspace.embedding_reindexing);
            assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after_v3);
            if !explicit_deny {
                request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
        }
    }).await;
}

/// A fill takes its fields from the active definition, so it also moves the entity to it.
/// Left on the old version, the field the fill added is one that version does not declare, and the next update
/// rejects the data it is already holding.
#[tokio::test]
async fn a_filled_entity_moves_to_the_version_it_was_filled_for_and_stays_updatable() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::{entity_entities, schema_schemas};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let key = format!("Bearer {}", tenant.api_key);
        let schema = |fields| {
            serde_json::from_value(json!({
                "name": "note",
                "entity_types": {"note": {"fields": fields}}
            }))
            .unwrap()
        };
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(json!({"title": {"type": "string", "required": true}})),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let entity = entity_entities::create(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: json!({"title": "before"}),
            },
            None,
        )
        .await
        .unwrap();
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(json!({
                "title": {"type": "string", "required": true},
                "priority": {"type": "integer", "required": true, "default": 7}
            })),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();

        let response = request
            .post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", &key)
            .await;
        response.assert_status(StatusCode::ACCEPTED);
        let job_id = response.json::<serde_json::Value>()["migration_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        finish_via_api(
            &request,
            &ctx,
            job_id,
            &tenant.api_key,
            &format!("/api/migration-jobs/{job_id}"),
        )
        .await;

        let filled = entity_entities::get(&ctx.db, tenant.workspace_id, entity.id)
            .await
            .unwrap();
        assert_eq!(filled.data, json!({"title": "before", "priority": 7}));
        assert_eq!(filled.schema_version, 2);

        let updated = entity_entities::update(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::UpdateEntityInput {
                provenance: None,
                id: entity.id,
                data: json!({"title": "after", "priority": 8}),
                updated_by: None,
                expected_updated_at: None,
            },
        )
        .await
        .expect("a filled entity is still updatable");
        assert_eq!(updated.data, json!({"title": "after", "priority": 8}));
    })
    .await;
}

/// The active version can reject an entity for a reason filling cannot fix, such as a field whose type changed.
/// That entity keeps its data and its version: moving it would leave a row no later write could save.
#[tokio::test]
async fn an_entity_the_active_version_rejects_is_left_as_it_is() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::{entity_entities, schema_schemas};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let api_key = tenant.api_key.clone();
        let schema = |fields| {
            serde_json::from_value(json!({
                "name": "note",
                "entity_types": {"note": {"fields": fields}}
            }))
            .unwrap()
        };
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(json!({"title": {"type": "string", "required": true}})),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let entity = entity_entities::create(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: json!({"title": "before"}),
            },
            None,
        )
        .await
        .unwrap();
        // The title type changes, so no default can make this entity valid for the new version.
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            schema(json!({
                "title": {"type": "integer", "required": true},
                "priority": {"type": "integer", "required": true, "default": 7}
            })),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();

        let response = request
            .post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {api_key}"))
            .await;
        response.assert_status(StatusCode::ACCEPTED);
        let job_id = response.json::<serde_json::Value>()["migration_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let path = format!("/api/migration-jobs/{job_id}");
        finish_via_api(&request, &ctx, job_id, &api_key, &path).await;

        let unchanged = entity_entities::get(&ctx.db, tenant.workspace_id, entity.id)
            .await
            .unwrap();
        assert_eq!(unchanged.data, json!({"title": "before"}));
        assert_eq!(unchanged.schema_version, 1);

        let job = request
            .get(&path)
            .add_header("Authorization", format!("Bearer {api_key}"))
            .await
            .json::<serde_json::Value>();
        assert_eq!(job["result"]["entities_updated"], 0, "{job}");
        assert_eq!(job["result"]["entities_skipped"], 1, "{job}");
        assert_eq!(job["result"]["fields_filled"], 0, "{job}");
    })
    .await;
}

/// A schema change that only adds a relation type leaves existing entities valid but behind.
/// The fill migration must move them, or the new relation type can never be used on them.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one schema history goes from a rejected relation through the migration to a created relation"
)]
async fn a_behind_but_valid_entity_migrates_and_can_use_a_new_relation_type() {
    use axum::http::StatusCode;
    use serde_json::json;
    use yorishiro::models::{entity_entities, entity_relations, schema_schemas};

    boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let key = format!("Bearer {}", tenant.api_key);
        let definition = |relation_types: serde_json::Value| {
            serde_json::from_value(json!({
                "name": "note",
                "entity_types": {
                    "note": {"fields": {"title": {"type": "string", "required": true}}},
                    "project": {"fields": {"title": {"type": "string", "required": true}}}
                },
                "relation_types": relation_types
            }))
            .unwrap()
        };
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            definition(json!({})),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let note = entity_entities::create(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: json!({"title": "note"}),
            },
            None,
        )
        .await
        .unwrap();
        let project = entity_entities::create(
            &ctx.db,
            tenant.workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "project".into(),
                data: json!({"title": "project"}),
            },
            None,
        )
        .await
        .unwrap();
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            definition(json!({"note_for": {"source": "note", "target": "project"}})),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();

        let relation = || entity_relations::CreateRelationInput {
            source_id: note.id,
            target_id: project.id,
            relation_type: "note_for".into(),
            properties: json!({}),
        };
        // The error names the versions involved and the migration that moves the entity.
        let Err(error) = entity_relations::create(&ctx.db, tenant.workspace_id, relation()).await
        else {
            panic!("the new relation type must not apply to a behind entity");
        };
        let message = error.to_string();
        assert!(message.contains("schema version 1"), "{message}");
        assert!(message.contains("active version is 2"), "{message}");
        assert!(message.contains("fill_entity_defaults"), "{message}");

        let preview = entity_entities::migration_dry_run(&ctx.db, tenant.workspace_id)
            .await
            .unwrap();
        assert_eq!(preview.behind_but_valid, 2);
        assert_eq!(preview.needs_values, 0);

        let response = request
            .post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", &key)
            .await;
        response.assert_status(StatusCode::ACCEPTED);
        let job_id = response.json::<serde_json::Value>()["migration_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        finish_via_api(
            &request,
            &ctx,
            job_id,
            &tenant.api_key,
            &format!("/api/migration-jobs/{job_id}"),
        )
        .await;

        for (id, title) in [(note.id, "note"), (project.id, "project")] {
            let migrated = entity_entities::get(&ctx.db, tenant.workspace_id, id)
                .await
                .unwrap();
            assert_eq!(migrated.schema_version, 2);
            assert_eq!(migrated.data, json!({"title": title}));
        }
        entity_relations::create(&ctx.db, tenant.workspace_id, relation())
            .await
            .expect("the new relation type applies after the migration");
    })
    .await;
}
