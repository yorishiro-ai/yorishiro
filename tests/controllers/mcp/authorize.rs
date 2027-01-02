use crate::controllers::mcp::{call_tool, initialize, tool_result_json};
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
use chrono::Utc;
use serde_json::json;
use yorishiro::App;

#[tokio::test]
async fn mcp_authentication_database_failure_is_redacted() {
    if !crate::require_sqlite_backend() {
        return;
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        // Direct write (c): fault injection breaking the authentication lookup in this isolated test database.
        crate::requests::fixtures::rename_table(&ctx.db, "access_keys", "private_auth_diagnostic")
            .await;
        let response = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", "Bearer not-a-real-key")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await;
        response.assert_status(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!response.text().contains("access_keys"));
        assert!(!response.text().contains("private_auth_diagnostic"));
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
        crate::requests::fixtures::create_schema(&request, &format!("Bearer {}", tenant.api_key), &definition).await;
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
        let session = initialize(&request, &key.plaintext).await;
        request.get("/api/schemas/active").add_header("Authorization", format!("Bearer {}", key.plaintext)).await.assert_status_ok();
        assert_eq!(count().await, 1);
        let read = call_tool(&request, &session, &key.plaintext, "get_active_schema", json!({})).await;
        assert_eq!(tool_result_json(&read)["version"], 1);
        assert_eq!(count().await, 1, "a second request within the minute must not rewrite the row");
        assert!(Entity::find_by_id(key.id).one(&ctx.db).await.unwrap().unwrap().last_used_at.is_some());
    }).await;
}

#[tokio::test]
async fn expired_keys_are_rejected_over_rest_and_an_existing_mcp_session() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let session = initialize(&request, &tenant.api_key).await;
        let before = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "get_caller_identity",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(before["result"]["isError"], false);
        let (prefix, _) = tenant.api_key.split_once('_').unwrap();
        let id = yorishiro::models::access_keys::Entity::find()
            .filter(yorishiro::models::_entities::access_keys::Column::KeyPrefix.eq(prefix))
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .id;
        // Direct write (c): issuance rejects a past expiry, so time passing is injected by moving the stored expiry.
        yorishiro::models::access_keys::ActiveModel {
            id: Set(id),
            expires_at: Set(Some(
                (Utc::now() - chrono::Duration::seconds(1)).fixed_offset(),
            )),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("MCP-Session-Id", &session)
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_caller_identity","arguments":{}}}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"purge_expired_sessions".to_owned()),
            &loco_rs::task::Vars::from_cli_args(Vec::new()),
        )
        .await
        .unwrap();
        assert!(
            yorishiro::models::access_keys::Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {administrator_key}"))
            .await
            .assert_status_ok();
    })
    .await;
}
