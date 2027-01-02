use crate::controllers::mcp::{
    call_tool, initialize, mcp_call_with_authorization, tool_result_json,
};
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

#[tokio::test]
async fn access_key_tool_issues_tenant_scoped_keys_with_the_same_ceilings() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let administrator = crate::requests::fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let issuer = crate::requests::fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await.unwrap();
        let created = call_tool(&request, &session, &issuer.plaintext, "create_access_key", serde_json::json!({"resource_tags":{"Name":"tenant-scoped"}})).await;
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
        let updated = call_tool(&request, &session, &issuer.plaintext, "update_access_key", serde_json::json!({"access_key_id":record["access_key_id"].as_str().unwrap(),"resource_tags":{"Name":"renamed"},"enabled":false})).await;
        let updated = tool_result_json(&updated);
        assert_eq!(updated["resource_tags"]["Name"], "renamed");
        assert_eq!(updated["state"], "disabled");
        let listed = call_tool(&request, &session, &issuer.plaintext, "list_access_keys", serde_json::json!({})).await;
        assert!(tool_result_json(&listed)["keys"].as_array().unwrap().iter().any(|key| key["access_key_id"] == record["access_key_id"]));
        let deleted = call_tool(&request, &session, &issuer.plaintext, "delete_access_key", serde_json::json!({"access_key_id":record["access_key_id"].as_str().unwrap()})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        let missing = call_tool(&request, &session, &tenant.api_key, "delete_schema", serde_json::json!({"schema_id":Uuid::new_v4()})).await;
        assert_eq!(missing["result"]["isError"], true);
        assert!(missing.to_string().contains("was not found"));
    }).await;
}
