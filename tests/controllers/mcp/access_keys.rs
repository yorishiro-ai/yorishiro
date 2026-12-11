use axum::http::StatusCode;
use chrono::Utc;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

use super::*;

#[tokio::test]
async fn access_key_tool_issues_tenant_scoped_keys_with_the_same_ceilings() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let administrator = crate::requests::fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = crate::requests::fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await.unwrap();
        let created = mcp_call(&request, &session, &issuer.plaintext, 3, "tools/call", json!({"name":"create_access_key","arguments":{"resource_tags":{"Name":"tenant-scoped"}}})).await;
        let record = tool_result_json(&created);
        assert!(record["workspace_id"].is_null(), "record: {record:?}");
        let authorization = crate::requests::fixtures::basic_authorization(&record);
        let rest_identity = request.get("/api/caller-identity")
            .add_header("Authorization", &authorization)
            .await;
        rest_identity.assert_status(StatusCode::OK);
        let identity = mcp_call_with_authorization(&request, &session, &authorization, 8, "tools/call", json!({"name":"get_caller_identity","arguments":{}})).await;
        assert_eq!(tool_result_json(&identity), rest_identity.json::<Value>());
        let rest = request.post("/api/access-keys").add_header("Authorization", format!("Bearer {}", issuer.plaintext)).json(&json!({"resource_tags":{"Name":"rest-twin"}})).await;
        rest.assert_status(StatusCode::CREATED);
        let rest_record = rest.json::<Value>();
        assert!(rest_record["workspace_id"].is_null());
        let updated = mcp_call(&request, &session, &issuer.plaintext, 6, "tools/call", json!({"name":"update_access_key","arguments":{"access_key_id":record["access_key_id"].as_str().unwrap(),"resource_tags":{"Name":"renamed"},"enabled":false}})).await;
        let updated = tool_result_json(&updated);
        assert_eq!(updated["resource_tags"]["Name"], "renamed");
        assert_eq!(updated["state"], "disabled");
        let listed = mcp_call(&request, &session, &issuer.plaintext, 7, "tools/call", json!({"name":"list_access_keys","arguments":{}})).await;
        assert!(tool_result_json(&listed)["keys"].as_array().unwrap().iter().any(|key| key["access_key_id"] == record["access_key_id"]));
        let deleted = mcp_call(&request, &session, &issuer.plaintext, 4, "tools/call", json!({"name":"delete_access_key","arguments":{"access_key_id":record["access_key_id"].as_str().unwrap()}})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        let missing = mcp_call(&request, &session, &tenant.api_key, 5, "tools/call", json!({"name":"delete_schema","arguments":{"schema_id":Uuid::new_v4()}})).await;
        assert_eq!(missing["result"]["isError"], true);
        assert!(missing.to_string().contains("was not found"));
    }).await;
}

#[tokio::test]
async fn expired_keys_are_rejected_over_rest_and_an_existing_mcp_session() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator_key =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let session = initialize(&request).await;
        let before = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/call",
            json!({"name":"get_caller_identity","arguments":{}}),
        )
        .await;
        assert_eq!(before["result"]["isError"], false);
        let keys = request
            .get("/api/access-keys")
            .add_header("Authorization", format!("Bearer {administrator_key}"))
            .await
            .json::<Value>();
        let (prefix, _) = tenant.api_key.split_once('_').unwrap();
        let id = keys["keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|key| key["prefix"] == prefix)
            .unwrap()["access_key_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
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
        let after = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            3,
            "tools/call",
            json!({"name":"get_caller_identity","arguments":{}}),
        )
        .await;
        assert!(
            after["error"].is_object() || after["result"]["isError"] == true,
            "{after}"
        );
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
