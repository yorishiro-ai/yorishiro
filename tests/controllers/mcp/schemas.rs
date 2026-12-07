use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

use super::*;

#[tokio::test]
async fn rest_and_mcp_reject_a_definition_with_a_template() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let definition = json!({
            "name": "ambiguous",
            "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
        });
        let mut body = definition.clone();
        body["template_id"] = json!("task-management");
        let rest = request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&body)
            .await;
        rest.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let rest_error = rest.json::<Value>()["error"].clone();
        assert_eq!(rest_error["code"], "validation_failed");
        assert_eq!(
            rest_error["message"],
            "definition and template_id are mutually exclusive"
        );

        let session = initialize(&request).await;
        let mcp = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "create_schema",
            json!({"definition": definition, "template_id": "task-management"}),
        )
        .await;
        assert_eq!(mcp["result"]["isError"], true);
        assert_eq!(mcp["result"]["structuredContent"]["error"], rest_error);
        for name in ["ambiguous", "task-management"] {
            request
                .get(&format!("/api/schemas/active/{name}"))
                .add_header("Authorization", &auth)
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }
    })
    .await;
}

#[tokio::test]
async fn create_schema_advertises_the_inline_definition_contract() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let inventory = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/list",
            json!({}),
        )
        .await;
        let create_schema = tool_inventory(&inventory)
            .iter()
            .find(|tool| tool["name"] == "create_schema")
            .expect("create_schema tool");
        let validator = jsonschema::validator_for(&create_schema["inputSchema"]).unwrap();
        assert!(!validator.is_valid(&json!({"definition": 42})));
        assert!(!validator.is_valid(&json!({"definition": {"name": "notes"}})));
        assert!(!validator.is_valid(&json!({"definition": {"entity_types": {}}})));
        assert!(validator.is_valid(&json!({"definition": {
            "name": "notes", "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
        }})));
        assert!(validator.is_valid(&json!({"template_id": "task-management"})));
    })
    .await;
}

#[tokio::test]
async fn workspace_reads_record_access_key_usage_once_per_minute() {
    use sea_orm::{ConnectionTrait, EntityTrait};
    use yorishiro::models::access_keys::Entity;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let definition = json!({"name":"usage","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await.assert_status(StatusCode::CREATED);
        let key = crate::requests::fixtures::create_key(&ctx.db, tenant.workspace_id, Some(tenant.owner_id)).await.unwrap();
        let postgres = ctx.db.get_database_backend() == sea_orm::DbBackend::Postgres;
        let trigger = if postgres {
            "CREATE FUNCTION count_usage() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO usage_updates VALUES (1); RETURN NEW; END; $$;
             CREATE TRIGGER count_usage AFTER UPDATE OF last_used_at ON access_keys FOR EACH ROW EXECUTE FUNCTION count_usage()"
        } else {
            "CREATE TRIGGER count_usage AFTER UPDATE OF last_used_at ON access_keys BEGIN INSERT INTO usage_updates VALUES (1); END"
        };
        ctx.db.execute_unprepared("CREATE TABLE usage_updates (touch integer)").await.unwrap();
        if postgres {
            ctx.db.execute_unprepared("GRANT INSERT ON usage_updates TO yorishiro_app").await.unwrap();
        }
        ctx.db.execute_unprepared(trigger).await.unwrap();
        let count = async || {
            ctx.db.query_one_raw(sea_orm::Statement::from_string(ctx.db.get_database_backend(), "SELECT COUNT(*) AS total FROM usage_updates"))
                .await.unwrap().unwrap().try_get::<i64>("", "total").unwrap()
        };
        let session = initialize(&request).await;
        request.get("/api/schemas/active/usage").add_header("Authorization", format!("Bearer {}", key.plaintext)).await.assert_status_ok();
        assert_eq!(count().await, 1);
        let read = call_tool(&request, &session, &key.plaintext, "get_active_schema", json!({"schema_name":"usage"})).await;
        assert_eq!(tool_result_json(&read)["version"], 1);
        assert_eq!(count().await, 1, "a second request within the minute must not rewrite the row");
        assert!(Entity::find_by_id(key.id).one(&ctx.db).await.unwrap().unwrap().last_used_at.is_some());
    }).await;
}

#[tokio::test]
async fn schema_archive_preserves_history_and_version_sequence() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let definition = json!({"name":"archive-history","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let created = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await;
        created.assert_status(StatusCode::CREATED);
        let schema = created.json::<Value>()["schema"].clone();
        let id = schema["schema_id"].as_str().unwrap();
        let entity = request.post("/api/entities").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&json!({"schema_name":"archive-history","entity_type":"note","data":{"title":"retained"}})).await;
        entity.assert_status(StatusCode::CREATED);
        let entity_id = entity.json::<Value>()["entity_id"].as_str().unwrap().to_owned();
        let read_key = issue_access_key(&ctx, tenant.workspace_id, crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let denied = mcp_call(&request, &session, &read_key, 2, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":id}})).await;
        assert_eq!(denied["result"]["isError"], true);
        let archived = mcp_call(&request, &session, &tenant.api_key, 3, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":id}})).await;
        assert_eq!(tool_result_json(&archived)["status"], "archived");
        let retained = request.get(&format!("/api/entities/{entity_id}")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        retained.assert_status_ok();
        assert_eq!(retained.json::<Value>()["data"]["title"], "retained");
        let again = request.post(&format!("/api/schemas/{id}:archive")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        again.assert_status_ok();
        assert_eq!(again.json::<Value>(), tool_result_json(&archived));
        request.get("/api/schemas/active/archive-history").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::NOT_FOUND);
        request.get(&format!("/api/schemas/{id}")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
        let next = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await;
        next.assert_status(StatusCode::CREATED);
        assert_eq!(next.json::<Value>()["schema"]["version"], 2);
        let missing = mcp_call(&request, &session, &tenant.api_key, 4, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":Uuid::new_v4()}})).await;
        assert_eq!(missing["result"]["isError"], true);
    }).await;
}

#[tokio::test]
async fn delete_schema_tool_enforces_scope_and_removes_an_archived_version() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let definition = json!({"name":"delete-history","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let v1 = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await;
        v1.assert_status(StatusCode::CREATED);
        let v1_id = v1.json::<Value>()["schema"]["schema_id"].as_str().unwrap().to_owned();
        let v2 = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await;
        v2.assert_status(StatusCode::CREATED);
        let v2_id = v2.json::<Value>()["schema"]["schema_id"].as_str().unwrap().to_owned();
        let read_key = issue_access_key(&ctx, tenant.workspace_id, crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let denied = mcp_call(&request, &session, &read_key, 2, "tools/call", json!({"name":"delete_schema","arguments":{"schema_id":v1_id}})).await;
        assert_eq!(denied["result"]["isError"], true);
        request.post(&format!("/api/schemas/{v2_id}:archive")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
        let deleted = mcp_call(&request, &session, &tenant.api_key, 5, "tools/call", json!({"name":"delete_schema","arguments":{"schema_id":v2_id}})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        request.get(&format!("/api/schemas/{v2_id}")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::NOT_FOUND);
    }).await;
}
