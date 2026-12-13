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
async fn undo_does_not_restore_entities_a_fill_job_never_changed() {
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
        request
            .post(&format!("/api/migration-jobs/{fill_id}:undo"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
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
        for (version, fields) in [json!({"title": {"type": "string", "required": true}}),
            json!({"title": {"type": "string", "required": true}, "rank": {"type": "integer", "required": true, "default": 7}})]
            .into_iter().enumerate()
        {
            schema_schemas::create_schema(&ctx.db, tenant, workspace,
                serde_json::from_value(json!({"name": "note", "entity_types": {"note": {"fields": fields}}})).unwrap(),
                schema_schemas::SchemaOrigin::Inherit).await.unwrap();
            if version == 0 {
                entity_id = Some(entity_entities::create(&ctx.db, workspace, entity_entities::CreateEntityInput {
                    entity_type: "note".into(), data: json!({"title": "before"}),
                }, None).await.unwrap().id);
                let removed = entity_entities::create(&ctx.db, workspace, entity_entities::CreateEntityInput {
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
        assert_eq!(after.data, json!({"title": "before", "rank": 7}));
        assert_eq!(after.schema_version, before.schema_version);
        assert!(entity_entities::drift(&ctx.db, workspace, entity_id).await.unwrap().missing_fields.is_empty());
        let report = entity_entities::migration_dry_run(&ctx.db, workspace).await.unwrap();
        assert_eq!(report.needs_values, 0);
        assert_eq!(report.behind_but_valid, 1);
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 1);
        assert_eq!(embedding_dispatches(&ctx, workspace, marker_id.unwrap()).await, 0);
        let filled = request.get(&format!("/api/migration-jobs/{id}"))
            .add_header("Authorization", format!("Bearer {key}")).await;
        filled.assert_status_ok();
        assert_eq!(filled.json::<serde_json::Value>()["result"]["entities_updated"], 1);
        let response = request.post(&format!("/api/migration-jobs/{id}:undo"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(response.status_code(), StatusCode::ACCEPTED);
        let undo_id = response.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        finish_via_api(&request, &ctx, undo_id, &key, &format!("/api/migration-jobs/{undo_id}")).await;
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 2);
        assert_eq!(entity_entities::migration_dry_run(&ctx.db, workspace).await.unwrap().needs_values, 1);
        assert_eq!(entity_entities::drift(&ctx.db, workspace, entity_id).await.unwrap().missing_fields[0].name, "rank");

        let refill = request.post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", format!("Bearer {key}")).await;
        refill.assert_status(StatusCode::ACCEPTED);
        let refill_id = refill.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let refill_path = format!("/api/migration-jobs/{refill_id}");
        finish_via_api(&request, &ctx, refill_id, &key, &refill_path).await;
        let result = request.get(&refill_path).add_header("Authorization", format!("Bearer {key}")).await;
        assert!(result.json::<serde_json::Value>()["result"].get("undo_tokens").is_none());
        entity_entities::update(&ctx.db, workspace, entity_entities::UpdateEntityInput {
            id: entity_id, data: json!({"title": "later edit"}), updated_by: None, expected_updated_at: None,
        }).await.unwrap();
        let undo = request.post(&format!("{refill_path}:undo")).add_header("Authorization", format!("Bearer {key}")).await;
        undo.assert_status(StatusCode::ACCEPTED);
        let undo_id = undo.json::<serde_json::Value>()["migration_job_id"].as_str().unwrap().parse().unwrap();
        let undo_path = format!("/api/migration-jobs/{undo_id}");
        finish_via_api(&request, &ctx, undo_id, &key, &undo_path).await;
        let result = request.get(&undo_path).add_header("Authorization", format!("Bearer {key}")).await;
        assert_eq!(result.json::<serde_json::Value>()["result"]["changed_since_job"], 1);
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, json!({"title": "later edit"}));
        assert_eq!(embedding_dispatches(&ctx, workspace, entity_id).await, 3);
        entity_entities::update(&ctx.db, workspace, entity_entities::UpdateEntityInput {
            id: entity_id, data: before.data.clone(), updated_by: None, expected_updated_at: None,
        }).await.unwrap();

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
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);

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
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);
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
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);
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
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, before.data);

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
        assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after.data);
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
            assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after.data);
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
                queued.assert_status_ok();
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
            assert_eq!(entity_entities::get(&ctx.db, workspace, entity_id).await.unwrap().data, after.data);
            if !explicit_deny {
                request.put(&attachment).add_header("Authorization", format!("Bearer {iam_key}"))
                    .await.assert_status(StatusCode::NO_CONTENT);
            }
        }
    }).await;
}
