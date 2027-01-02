use crate::controllers::mcp::{call_tool, initialize, mcp_call, tool_inventory, tool_result_json};
use axum::http::StatusCode;
use sea_orm::{ColumnTrait, QueryFilter};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::{entity_entities, schema_schemas};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

#[tokio::test]
async fn update_entity_advertises_replacement_and_patch_entity_merge_patch() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let listed = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/list",
            json!({}),
        )
        .await;
        let tools = tool_inventory(&listed);
        let entity_id = Uuid::nil();
        let update = tools
            .iter()
            .find(|tool| tool["name"] == "update_entity")
            .expect("update_entity tool");
        let validator = jsonschema::validator_for(&update["inputSchema"]).unwrap();
        assert!(validator.is_valid(&json!({"entity_id": entity_id, "data": {}})));
        for args in [
            json!({"entity_id": entity_id}),
            json!({"entity_id": entity_id, "data": []}),
            json!({"entity_id": entity_id, "patch": {}}),
            json!({"entity_id": entity_id, "data": {}, "patch": {}}),
        ] {
            assert!(
                !validator.is_valid(&args),
                "{args}: {}",
                update["inputSchema"]
            );
            let response =
                call_tool(&request, &session, &tenant.api_key, "update_entity", args).await;
            assert!(
                response["error"]["code"] == -32602 || response["result"]["isError"] == true,
                "{response}"
            );
        }
        let patch = tools
            .iter()
            .find(|tool| tool["name"] == "patch_entity")
            .expect("patch_entity tool");
        let validator = jsonschema::validator_for(&patch["inputSchema"]).unwrap();
        assert!(validator.is_valid(&json!({"entity_id": entity_id, "title": "merged"})));
    })
    .await;
}

#[tokio::test]
async fn merge_patch_shares_validation_and_concurrency_across_rest_and_mcp() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"merge","entity_types":{"note":{"fields":{
                "title":{"type":"string","required":true},
                "details":{"type":"object","properties":{"keep":{"type":"string"},"drop":{"type":"string"}}},
                "tags":{"type":"array","items":{"type":"string"}}
            }}}})).await;
        let initial = crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{
                "title":"original","details":{"keep":"a","drop":"b"},"tags":["x","y"]
            },"provenance":{"origin_kind":"researched","usable_scope":"test"}})).await;
        let id = &initial["entity_id"];
        let path = format!("/api/entities/{}", id.as_str().unwrap());
        let media_type = "application/merge-patch+json";
        let spec = request.get("/docs/openapi.json").await.json::<Value>();
        let patch_operation = &spec["paths"]["/api/entities/{entity_id}"]["patch"];
        assert!(patch_operation["requestBody"]["content"][media_type]["schema"].is_object(), "{patch_operation}");

        let changes = json!({"details":{"drop":null},"tags":["z"]});
        let unsupported = request.patch(&path).add_header("Authorization", &auth).json(&changes).await;
        unsupported.assert_status(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(unsupported.headers()["accept-patch"], media_type);
        let patched = request.patch(&path).add_header("Authorization", &auth)
            .add_query_param("expected_updated_at", initial["updated_at"].as_str().unwrap())
            .text(changes.to_string()).content_type(media_type).await;
        patched.assert_status_ok();
        let patched = patched.json::<Value>();
        assert_eq!(patched["data"], json!({"title":"original","details":{"keep":"a"},"tags":["z"]}));
        assert_eq!(patched["provenance"], initial["provenance"]);

        let session = initialize(&request, &tenant.api_key).await;
        let stale = call_tool(&request, &session, &tenant.api_key, "patch_entity",
            json!({"entity_id":id,"title":"stale","expected_updated_at": initial["updated_at"]})).await;
        assert_eq!(stale["result"]["structuredContent"]["error"]["code"], "conflict", "{stale}");
        let invalid = request.patch(&path).add_header("Authorization", &auth)
            .text(r#"{"title":null}"#).content_type(media_type).await;
        invalid.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let patched_again = call_tool(&request, &session, &tenant.api_key, "patch_entity",
            json!({"entity_id":id,"title":"updated","expected_updated_at":patched["updated_at"]})).await;
        let patched_again = tool_result_json(&patched_again);
        assert_eq!(patched_again["data"], json!({"title":"updated","details":{"keep":"a"},"tags":["z"]}));
        assert_eq!(patched_again["provenance"], initial["provenance"]);
        request.patch(&path).add_header("Authorization", &auth)
            .add_query_param("expected_updated_at", patched["updated_at"].as_str().unwrap())
            .text(r#"{"title":"too late"}"#).content_type(media_type).await.assert_status(StatusCode::CONFLICT);
        let read = request.get(&path).add_header("Authorization", &auth).await;
        read.assert_status_ok();
        assert_eq!(read.json::<Value>(), patched_again);
    }).await;
}

#[tokio::test]
async fn update_entity_rejects_fields_not_declared_in_entity_data() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"note","entity_types":{"note":{"fields":{
                "details":{"type":"object","properties":{"text":{"type":"string"}}},
                "items":{"type":"array","items":{"type":"object","properties":{"text":{"type":"string"}}}}
            }}}})).await;
        let id = crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{}})).await["entity_id"].clone();
        let session = initialize(&request, &tenant.api_key).await;
        for data in [
            json!({"bogus_field": true}),
            json!({"details":{"bogus_field":true}}),
            json!({"items":[{"bogus_field":true}]}),
        ] {
            let response = call_tool(
                &request,
                &session,
                &tenant.api_key,
                "update_entity",
                json!({"entity_id":id,"data":data}),
            )
            .await;
            assert_eq!(response["result"]["isError"], true, "{response}");
            assert!(response.to_string().contains("bogus_field"), "{response}");
        }
        let current = request
            .get(&format!("/api/entities/{}", id.as_str().unwrap()))
            .add_header("Authorization", &auth)
            .await;
        current.assert_status_ok();
        assert_eq!(current.json::<Value>()["data"], json!({}));
    })
    .await;
}

#[tokio::test]
async fn update_entity_rejects_misspelled_conflict_guard() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let response = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "update_entity",
            json!({"entity_id":Uuid::now_v7(), "data":{}, "expect_updated_at":null}),
        )
        .await;
        assert!(
            response
                .to_string()
                .contains("unknown field `expect_updated_at`"),
            "{response}"
        );
    })
    .await;
}

#[tokio::test]
async fn patch_entity_fills_fields_a_newer_schema_version_added() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let mut schema = json!({"name": "note", "entity_types": {"note": {"fields": {
            "title": {"type": "string", "required": true}
        }}}});
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;
        let id = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type": "note", "data": {"title": "release on Friday"}}),
        )
        .await["entity_id"]
            .clone();
        schema["entity_types"]["note"]["fields"]["topic"] = json!({"type": "string"});
        schema["entity_types"]["note"]["fields"]["owner"] =
            json!({"type": "string", "required": true});
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;

        let session = initialize(&request, &tenant.api_key).await;
        let patch = async |arguments: Value| {
            call_tool(
                &request,
                &session,
                &tenant.api_key,
                "patch_entity",
                arguments,
            )
            .await
        };
        // Without the option the stored version still decides which fields exist.
        let stored = patch(json!({"entity_id": id, "topic": "release"})).await;
        assert!(stored.to_string().contains("topic"), "{stored}");
        assert_eq!(stored["result"]["isError"], true, "{stored}");
        // A required field of the active version cannot be left out.
        let partial =
            patch(json!({"entity_id": id, "to_active_schema": true, "topic": "release"})).await;
        assert_eq!(partial["result"]["isError"], true, "{partial}");
        assert!(partial.to_string().contains("owner"), "{partial}");

        let filled = patch(json!({
            "entity_id": id, "to_active_schema": true, "topic": "release", "owner": "ops"
        }))
        .await;
        let filled = tool_result_json(&filled);
        assert_eq!(filled["schema_version"], 2, "{filled}");

        // A field the active version dropped must be removed before the entity can claim it.
        schema["entity_types"]["note"]["fields"]
            .as_object_mut()
            .unwrap()
            .remove("topic");
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;
        let kept = patch(json!({"entity_id": id, "to_active_schema": true})).await;
        assert_eq!(kept["result"]["isError"], true, "{kept}");
        assert!(kept.to_string().contains("topic"), "{kept}");
        let dropped =
            patch(json!({"entity_id": id, "to_active_schema": true, "topic": null})).await;
        assert_eq!(tool_result_json(&dropped)["schema_version"], 3, "{dropped}");
        assert_eq!(
            filled["data"],
            json!({"title": "release on Friday", "topic": "release", "owner": "ops"})
        );
    })
    .await;
}

#[tokio::test]
async fn migration_previews_and_fills_required_array_item_fields() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut schema = json!({"name": "order", "entity_types": {"order": {"fields": {
            "lines": {"type": "array", "items": {"type": "object", "properties": {
                "sku": {"type": "string", "required": true}, "qty": {"type": "integer"}
            }}}
        }}}});
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;
        let id = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type":"order", "data": {
                "lines": [{"sku":"A"}, {"sku":"B", "qty":3}, {"sku":"C"}]
            }}),
        )
        .await["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        schema["entity_types"]["order"]["fields"]["lines"]["items"]["properties"]["qty"] =
            json!({"type":"integer", "required":true, "default":1});
        crate::requests::fixtures::create_schema(&request, &auth, &schema).await;

        let session = initialize(&request, &tenant.api_key).await;
        let preview = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "preview_migration",
            json!({}),
        )
        .await;
        let preview = tool_result_json(&preview);
        let rest_preview = request
            .get("/api/migration-jobs/preview")
            .add_header("Authorization", &auth)
            .await;
        rest_preview.assert_status_ok();
        assert_eq!(rest_preview.json::<Value>(), preview);

        let fill = request
            .post("/api/migration-jobs/fill-defaults")
            .add_header("Authorization", &auth)
            .await;
        fill.assert_status(StatusCode::ACCEPTED);
        let job_id = crate::requests::fixtures::uuid(&fill.json::<Value>()["migration_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            job_id,
            &tenant.api_key,
            &format!("/api/migration-jobs/{job_id}"),
        )
        .await;
        let after = request
            .get(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await;
        after.assert_status_ok();
        let lines = &after.json::<Value>()["data"]["lines"];
        assert_eq!(
            (preview["needs_values"].clone(), lines.clone()),
            (
                json!(1),
                json!([
                    {"sku":"A", "qty":1}, {"sku":"B", "qty":3}, {"sku":"C", "qty":1}
                ])
            )
        );
        assert_eq!(
            preview["by_entity_type"][0]["missing_required"],
            json!(["/lines/0/qty", "/lines/2/qty"])
        );
    })
    .await;
}

/// The `fill_defaults` MCP path must be discoverable, execute with Migration scope, persist its
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the same migration data checks MCP scope, queued policy changes, worker effects, and undo"
)]
async fn fill_defaults_mcp_executes_and_enforces_migration_scope() {
    use sea_orm::EntityTrait;
    boot_request::<App, _, _>(|request, ctx| async move {
        let TestTenant {
            tenant_id,
            workspace_id,
            api_key: migration_key,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant_id).await;
        let read_key = issue_access_key(&ctx, workspace_id, administrator).await;

        let v1 = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": {
                "note": { "fields": { "title": { "type": "string", "required": true } } }
            }
        }))
        .expect("parse v1 definition");
        schema_schemas::create_schema(
            &ctx.db,
            tenant_id,
            workspace_id,
            v1,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create v1 schema");
        let entity = crate::requests::fixtures::insert_entity(
            &ctx.db,
            workspace_id,
            "note",
            json!({ "title": "before" }),
        )
        .await
        .expect("create entity on v1");
        let v2 = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": {
                "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "priority": { "type": "integer", "required": true, "default": 7 }
                } }
            }
        }))
        .expect("parse v2 definition");
        schema_schemas::create_schema(
            &ctx.db,
            tenant_id,
            workspace_id,
            v2,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create v2 schema");

        let session = initialize(&request, &read_key).await;
        let tools = mcp_call(&request, &session, &read_key, 2, "tools/list", json!({})).await;
        assert!(
            tools["result"]["tools"]
                .as_array()
                .expect("tools list")
                .iter()
                .any(|tool| tool["name"] == "fill_entity_defaults")
        );

        let denied = call_tool(
            &request,
            &session,
            &read_key,
            "fill_entity_defaults",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .expect("denial text")
                .contains("IAM policy")
        );
        let unchanged = entity_entities::get(&ctx.db, workspace_id, entity.id)
            .await
            .expect("read denied entity");
        assert_eq!(unchanged.data, json!({ "title": "before" }));

        let call = call_tool(
            &request,
            &session,
            &migration_key,
            "fill_entity_defaults",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(call["result"]["isError"], false, "MCP call: {call}");
        let report: Value = serde_json::from_str(
            call["result"]["content"][0]["text"]
                .as_str()
                .expect("report text"),
        )
        .expect("serialized fill_defaults report");
        assert!(report["migration_job_id"].as_str().is_some());
        assert!(report.get("entities_updated").is_none());
        let job_id: Uuid = crate::requests::fixtures::uuid(&report["migration_job_id"]);
        let pending = entity_entities::get(&ctx.db, workspace_id, entity.id)
            .await
            .unwrap();
        assert_eq!(pending.data, json!({"title": "before"}));
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            job_id,
            &migration_key,
            &format!("/api/migration-jobs/{job_id}"),
        )
        .await;

        let updated = entity_entities::get(&ctx.db, workspace_id, entity.id)
            .await
            .expect("read filled entity");
        assert_eq!(updated.data, json!({ "title": "before", "priority": 7 }));
        // The filled fields come from the active definition, so the entity moves to it: on the older version the new field would be rejected by the next update.
        assert_eq!(updated.schema_version, 2);
        let job_id: Uuid = crate::requests::fixtures::uuid(&report["migration_job_id"]);

        let denied = call_tool(
            &request,
            &session,
            &read_key,
            "undo_migration_job",
            serde_json::json!({"migration_job_id":job_id}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        let status = call_tool(
            &request,
            &session,
            &migration_key,
            "get_migration_job",
            serde_json::json!({"migration_job_id":job_id}),
        )
        .await;
        assert_eq!(status["result"]["isError"], false);
        let status: Value =
            serde_json::from_str(status["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let rest = request
            .get(&format!("/api/migration-jobs/{job_id}"))
            .add_header("Authorization", format!("Bearer {migration_key}"))
            .await;
        rest.assert_status(StatusCode::OK);
        assert_eq!(status, rest.json::<Value>());
        let missing = call_tool(
            &request,
            &session,
            &migration_key,
            "get_migration_job",
            serde_json::json!({"migration_job_id":Uuid::new_v4()}),
        )
        .await;
        assert_eq!(missing["result"]["isError"], true);
        let undo = call_tool(
            &request,
            &session,
            &migration_key,
            "undo_migration_job",
            serde_json::json!({"migration_job_id":job_id}),
        )
        .await;
        assert_eq!(undo["result"]["isError"], false, "{undo}");
        let undo: Value =
            serde_json::from_str(undo["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(undo["snapshot_job_id"], job_id.to_string());
        let undo_id = crate::requests::fixtures::uuid(&undo["migration_job_id"]);
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            undo_id,
            &migration_key,
            &format!("/api/migration-jobs/{undo_id}"),
        )
        .await;
        let restored = entity_entities::get(&ctx.db, workspace_id, entity.id)
            .await
            .expect("read undone entity");
        assert_eq!(restored.data, json!({ "title": "before" }));
        assert_eq!(restored.schema_version, 1);

        let denied = call_tool(
            &request,
            &session,
            &read_key,
            "reindex_workspace",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        let reindex = call_tool(
            &request,
            &session,
            &migration_key,
            "reindex_workspace",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(reindex["result"]["isError"], false, "{reindex}");
        let reindex = tool_result_json(&reindex);
        let reindex_id: Uuid = crate::requests::fixtures::uuid(&reindex["migration_job_id"]);
        let outbox =
            yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(reindex_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("committed reindex dispatch");
        assert_eq!(outbox.workspace_id, Some(workspace_id));
        let status = call_tool(
            &request,
            &session,
            &migration_key,
            "get_migration_job",
            serde_json::json!({"migration_job_id":reindex_id}),
        )
        .await;
        assert_eq!(status["result"]["isError"], false, "{status}");
        let status = tool_result_json(&status);
        assert_eq!(status["job_name"], "reindex");
        let rest = request
            .get(&format!("/api/migration-jobs/{reindex_id}"))
            .add_header("Authorization", format!("Bearer {migration_key}"))
            .await;
        rest.assert_status(StatusCode::OK);
        assert_eq!(rest.json::<Value>()["job_name"], status["job_name"]);
        assert_eq!(
            rest.json::<Value>()["migration_job_id"],
            status["migration_job_id"]
        );

        let fill_entry = yorishiro::models::job_results::Entity::find()
            .filter(yorishiro::models::_entities::job_results::Column::Action.eq("fill_defaults"))
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("fill_defaults job result");
        let fill_entry = serde_json::json!({"detail": fill_entry.detail});
        assert_eq!(fill_entry["detail"]["schema_name"], "note");
        assert_eq!(fill_entry["detail"]["job_id"], job_id.to_string());
        assert_eq!(fill_entry["detail"]["entities_updated"], 1);
        assert_eq!(fill_entry["detail"]["fields_filled"], 1);
    })
    .await;
}

#[tokio::test]
async fn entity_version_tools_list_and_restore_history() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let versioning_path = format!("/api/workspaces/{}/versioning", tenant.workspace_id);
        request
            .put(&versioning_path)
            .add_header("Authorization", &auth)
            .json(&json!({"versioning": "enabled"}))
            .await
            .assert_status_ok();
        crate::requests::fixtures::create_schema(
            &request,
            &auth,
            &json!({"name":"notes","entity_types":{"note":{"fields":{"value":{"type":"string"}}}}}),
        )
        .await;
        let created = crate::requests::fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type":"note","data":{"value":"one"}}),
        )
        .await;
        let id: Uuid = crate::requests::fixtures::uuid(&created["entity_id"]);
        request
            .put(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .json(&json!({"data":{"value":"two"}}))
            .await
            .assert_status_ok();

        let session = initialize(&request, &tenant.api_key).await;
        let state = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "get_workspace_versioning",
            json!({"workspace_id": tenant.workspace_id}),
        )
        .await;
        assert_eq!(tool_result_json(&state)["versioning"], "enabled");
        let listed = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_entity_versions",
            json!({"entity_id": id}),
        )
        .await;
        let listed = tool_result_json(&listed);
        assert_eq!(listed.as_array().unwrap().len(), 2);
        assert_eq!(listed[1]["data"]["value"], "one");
        let restored = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "restore_entity_version",
            json!({"entity_id": id, "version": 1}),
        )
        .await;
        let restored = tool_result_json(&restored);
        assert_eq!(restored["version"], 3);
        assert_eq!(restored["data"]["value"], "one");
    })
    .await;
}
