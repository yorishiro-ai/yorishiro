use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

use super::*;

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one schema exercises tag updates, deletion guards and recreation across both entry points"
)]
async fn schema_body_tags_and_deletion_use_the_same_rules_in_rest_and_mcp() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let definition = json!({
            "name": "notes",
            "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
        });
        let create = async || {
            let response = request
                .post("/api/schemas")
                .add_header("Authorization", &auth)
                .json(&definition)
                .await;
            response.assert_status(StatusCode::CREATED);
            response.json::<Value>()["schema"].clone()
        };
        let first = create().await;
        let body = &first["schema_id"];
        let path = format!("/api/schemas/{}", body.as_str().unwrap());
        let entity = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"title":"keep"}}))
            .await;
        entity.assert_status(StatusCode::CREATED);
        let entity_id = entity.json::<Value>()["entity_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(create().await["version"], 2);

        let tagged = request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"resource_tags":{"Name":"Notes","Owner":"Me"}}))
            .await;
        tagged.assert_status_ok();
        assert_eq!(tagged.json::<Value>()["active_version"], 2);
        let session = initialize(&request).await;
        let patched = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "update_schema",
            json!({"schema_id":body,"resource_tags":{"Name":null,"Stage":"Dev"}}),
        )
        .await;
        assert_eq!(
            tool_result_json(&patched)["resource_tags"],
            json!({"Owner":"Me","Stage":"Dev"})
        );
        assert_eq!(
            tool_result_json(&patched)["name"],
            format!(
                "schema-{}",
                body.as_str().unwrap().parse::<Uuid>().unwrap().simple()
            )
        );
        request
            .patch(&path)
            .add_header("Authorization", &auth)
            .json(&json!({"resource_tags":{"yrn:reserved":"no"}}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        let exact = request
            .get(&format!("{path}/versions/1"))
            .add_header("Authorization", &auth)
            .await;
        exact.assert_status_ok();
        assert_eq!(exact.json::<Value>()["definition"], first["definition"]);

        let blocked = request
            .delete(&format!("{path}?all_versions=true"))
            .add_header("Authorization", &auth)
            .await;
        blocked.assert_status(StatusCode::CONFLICT);
        assert!(blocked.text().contains("entities"), "{}", blocked.text());
        let blocked_mcp = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "delete_schema",
            json!({"schema_id":body,"all_versions":true}),
        )
        .await;
        assert_eq!(blocked_mcp["result"]["isError"], true);
        assert!(blocked_mcp.to_string().contains("entities"));

        request
            .delete(&format!("/api/entities/{entity_id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let deleted = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "delete_schema",
            json!({"schema_id":body,"all_versions":true}),
        )
        .await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        request
            .get(&path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        request
            .get("/api/schemas/active")
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let recreated = call_tool(&request, &session, &tenant.api_key, "create_schema", {
            let mut arguments = definition.clone();
            arguments["schema_name"] = json!("Notes");
            arguments
        })
        .await;
        let recreated = &tool_result_json(&recreated)["schema"];
        assert_ne!(recreated["schema_id"], *body);
        assert_eq!(recreated["version"], 1);
        let new_path = format!("/api/schemas/{}", recreated["schema_id"].as_str().unwrap());
        let record = request
            .get(&new_path)
            .add_header("Authorization", &auth)
            .await;
        record.assert_status_ok();
        assert_eq!(record.json::<Value>()["resource_tags"], json!({}));
        assert_eq!(record.json::<Value>()["name"], "Notes");
        request
            .delete(&new_path)
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NO_CONTENT);
    })
    .await;
}

#[tokio::test]
async fn schema_body_and_exact_versions_are_available_over_rest_and_mcp() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::_entities::schema_schemas::{Column, Entity};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let session = initialize(&request).await;
        let definition = |name| json!({"name":name,"entity_types":{"note":{"fields":{"title":{"type":"string"}}}}});
        let created = request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&definition("first")).await;
        created.assert_status(StatusCode::CREATED);
        let body = created.json::<Value>()["schema"]["schema_id"].clone();
        let created = call_tool(&request, &session, &tenant.api_key, "create_schema",
            definition("second")).await;
        let second = &created["result"]["structuredContent"]["schema"];
        assert_eq!(second["schema_id"], body, "{created}");
        assert_eq!(second["status"], "active", "{created}");
        let path = format!("/api/schemas/{}", body.as_str().unwrap());
        let rest_body = request.get(&path).add_header("Authorization", &auth).await;
        rest_body.assert_status_ok();
        let record = rest_body.json::<Value>();
        assert_eq!(record["schema_id"], body);
        assert_eq!(record["active_version"], 2);
        let mcp_body = call_tool(&request, &session, &tenant.api_key, "get_schema", json!({"schema_id":body})).await;
        assert_eq!(mcp_body["result"]["structuredContent"], record);

        let listed = request.get(&format!("{path}/versions")).add_header("Authorization", &auth).await;
        listed.assert_status_ok();
        let versions = listed.json::<Value>();
        assert_eq!(versions.as_array().unwrap().len(), 2);
        let mcp_versions = call_tool(&request, &session, &tenant.api_key, "list_schema_versions", json!({"schema_id":body})).await;
        let versions_json = mcp_versions["result"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(serde_json::from_str::<Value>(versions_json).unwrap(), versions);
        let exact = request.get(&format!("{path}/versions/1")).add_header("Authorization", &auth).await;
        exact.assert_status_ok();
        let version = exact.json::<Value>();
        assert_eq!(version["name"], "first");
        assert_eq!(version["status"], "archived");
        assert_eq!(version["schema_id"], body);
        let mcp = call_tool(&request, &session, &tenant.api_key, "get_schema_version", json!({"schema_id":body,"version":1})).await;
        assert_eq!(mcp["result"]["structuredContent"], version);
        request.get(&format!("{path}/versions/99")).add_header("Authorization", &auth)
            .await.assert_status(StatusCode::NOT_FOUND);
        request.delete(&format!("{path}/versions/2")).add_header("Authorization", &auth)
            .await.assert_status(StatusCode::CONFLICT);
        let old_id = Entity::find().filter(Column::WorkspaceId.eq(tenant.workspace_id))
            .filter(Column::Version.eq(2)).one(&ctx.db).await.unwrap().unwrap().id;
        assert_ne!(json!(old_id), body);
        assert!(!versions.to_string().contains(&old_id.to_string()));
        request.get(&format!("/api/schemas/{old_id}/versions/2")).add_header("Authorization", &auth)
            .await.assert_status(StatusCode::NOT_FOUND);
        let missing = call_tool(&request, &session, &tenant.api_key, "archive_schema",
            json!({"schema_id":old_id,"version":2})).await;
        assert_eq!(missing["result"]["isError"], true);
        let archived = request.post(&format!("{path}/versions/2/archive")).add_header("Authorization", &auth).await;
        archived.assert_status_ok();
        assert_eq!(archived.json::<Value>()["status"], "archived");
        assert_eq!(archived.json::<Value>()["schema_id"], body);
        let deleted = call_tool(&request, &session, &tenant.api_key, "delete_schema_version", json!({"schema_id":body,"version":1})).await;
        assert_eq!(deleted["result"]["structuredContent"]["deleted"], true);
        request.get(&format!("{path}/versions/1")).add_header("Authorization", &auth)
            .await.assert_status(StatusCode::NOT_FOUND);
    }).await;
}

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
        body["template_id"] = json!(Uuid::new_v4());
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
        let mcp = call_tool(&request, &session, &tenant.api_key, "create_schema", body).await;
        assert_eq!(mcp["result"]["isError"], true);
        assert_eq!(mcp["result"]["structuredContent"]["error"], rest_error);
        request
            .get("/api/schemas/active")
            .add_header("Authorization", &auth)
            .await
            .assert_status(StatusCode::NOT_FOUND);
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
        assert!(!validator.is_valid(&json!({"name": "notes"})));
        assert!(!validator.is_valid(&json!({"entity_types": {}})));
        assert!(validator.is_valid(&json!({
            "name": "notes", "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
        })));
        assert!(validator.is_valid(&json!({"template_id": Uuid::new_v4()})));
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
        request.get("/api/schemas/active").add_header("Authorization", format!("Bearer {}", key.plaintext)).await.assert_status_ok();
        assert_eq!(count().await, 1);
        let read = call_tool(&request, &session, &key.plaintext, "get_active_schema", json!({})).await;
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
        let entity = request.post("/api/entities").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&json!({"entity_type":"note","data":{"title":"retained"}})).await;
        entity.assert_status(StatusCode::CREATED);
        let entity_id = entity.json::<Value>()["entity_id"].as_str().unwrap().to_owned();
        let read_key = issue_access_key(&ctx, tenant.workspace_id, crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let denied = mcp_call(&request, &session, &read_key, 2, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":id,"version":1}})).await;
        assert_eq!(denied["result"]["isError"], true);
        let archived = mcp_call(&request, &session, &tenant.api_key, 3, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":id,"version":1}})).await;
        assert_eq!(tool_result_json(&archived)["status"], "archived");
        let retained = request.get(&format!("/api/entities/{entity_id}")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        retained.assert_status_ok();
        assert_eq!(retained.json::<Value>()["data"]["title"], "retained");
        let again = request.post(&format!("/api/schemas/{id}/versions/1/archive")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        again.assert_status_ok();
        assert_eq!(again.json::<Value>(), tool_result_json(&archived));
        request.get("/api/schemas/active").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::NOT_FOUND);
        request.get(&format!("/api/schemas/{id}")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
        let next = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&definition).await;
        next.assert_status(StatusCode::CREATED);
        assert_eq!(next.json::<Value>()["schema"]["version"], 2);
        let missing = mcp_call(&request, &session, &tenant.api_key, 4, "tools/call", json!({"name":"archive_schema","arguments":{"schema_id":Uuid::new_v4(),"version":1}})).await;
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
        let read_key = issue_access_key(&ctx, tenant.workspace_id, crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let denied = mcp_call(&request, &session, &read_key, 2, "tools/call", json!({"name":"delete_schema","arguments":{"schema_id":v1_id}})).await;
        assert_eq!(denied["result"]["isError"], true);
        request.post(&format!("/api/schemas/{v1_id}/versions/2/archive")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
        let deleted = mcp_call(&request, &session, &tenant.api_key, 5, "tools/call", json!({"name":"delete_schema_version","arguments":{"schema_id":v1_id,"version":2}})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        request.get(&format!("/api/schemas/{v1_id}/versions/2")).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status(StatusCode::NOT_FOUND);
    }).await;
}

#[tokio::test]
async fn a_null_page_argument_is_absent_for_bridged_tools() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let listed = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/call",
            json!({"name":"list_schemas","arguments":{"limit":null,"offset":null}}),
        )
        .await;
        assert_ne!(listed["result"]["isError"], true, "{listed}");
        assert!(tool_result_json(&listed).is_array());
    })
    .await;
}
