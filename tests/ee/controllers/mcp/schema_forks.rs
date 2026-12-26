use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

use super::*;

#[tokio::test]
async fn schema_fork_tools_match_rest_and_enforce_workspace_scope() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_admin_key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let session = initialize(&request).await;
        let source = request.post("/api/schemas").add_header("Authorization", format!("Bearer {}", tenant.api_key)).json(&crate::requests::fixtures::task_management()).await;
        source.assert_status(StatusCode::CREATED);
        let source: Value = source.json();
        let target = request.post("/api/workspaces").add_header("Authorization", format!("Bearer {tenant_admin_key}")).json(&json!({"resource_tags":{"Name":"fork target"}})).await;
        target.assert_status(StatusCode::CREATED);
        let target: Value = target.json();
        let workspace_id = target["workspace_id"].as_str().unwrap().parse().unwrap();
        let key = issue_access_key(&ctx, workspace_id, tenant.owner_id).await;
        let read_key = issue_access_key(&ctx, workspace_id, crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await).await;
        let input = json!({"workspace_id":workspace_id,"source_workspace_id":tenant.workspace_id,"source_schema_id":source["schema"]["schema_id"],"source_schema_version":1});
        let denied = mcp_call(&request, &session, &read_key, 2, "tools/call", json!({"name":"create_schema_fork","arguments":input})).await;
        assert_eq!(denied["result"]["isError"], true);
        let created = mcp_call(&request, &session, &key, 3, "tools/call", json!({"name":"create_schema_fork","arguments":input})).await;
        let fork = tool_result_json(&created);
        let id = fork["fork_id"].as_str().unwrap();
        let rest = request.get(&format!("/api/schema-forks/{id}")).add_header("Authorization", format!("Bearer {key}")).add_header("x-workspace-id", workspace_id.to_string()).await;
        rest.assert_status_ok();
        assert_eq!(fork, rest.json::<Value>());
        let listed = mcp_call(&request, &session, &read_key, 4, "tools/call", json!({"name":"list_schema_forks","arguments":{"workspace_id":workspace_id}})).await;
        assert_eq!(tool_result_json(&listed), json!([fork.clone()]));
        let stale = mcp_call(&request, &session, &key, 6, "tools/call", json!({"name":"update_schema_fork","arguments":{"workspace_id":workspace_id,"fork_id":id,"definition":fork["definition"],"expected_fork_schema_version":99}})).await;
        assert_eq!(stale["result"]["isError"], true);
        let updated = mcp_call(&request, &session, &key, 7, "tools/call", json!({"name":"update_schema_fork","arguments":{"workspace_id":workspace_id,"fork_id":id,"definition":fork["definition"],"expected_fork_schema_version":fork["fork_schema_version"]}})).await;
        assert_eq!(tool_result_json(&updated)["fork_id"], fork["fork_id"]);
        let denied = mcp_call(&request, &session, &read_key, 8, "tools/call", json!({"name":"delete_schema_fork","arguments":{"workspace_id":workspace_id,"fork_id":id}})).await;
        assert_eq!(denied["result"]["isError"], true);
        let deleted = mcp_call(&request, &session, &key, 9, "tools/call", json!({"name":"delete_schema_fork","arguments":{"workspace_id":workspace_id,"fork_id":id}})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        request.get(&format!("/api/schema-forks/{id}")).add_header("Authorization", format!("Bearer {key}")).add_header("x-workspace-id", workspace_id.to_string()).await.assert_status(StatusCode::NOT_FOUND);
        request.get(&format!("/api/schemas/{}", source["schema"]["schema_id"].as_str().unwrap())).add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_status_ok();
    }).await;
}
