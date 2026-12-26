use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

use super::*;

#[tokio::test]
async fn worker_class_tools_match_rest_and_enforce_schema_scope() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let saved = crate::controllers::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "update_workspace_worker_class",
            serde_json::json!({"worker_class":"shared"}),
        )
        .await;
        assert_eq!(tool_result_json(&saved), json!({}));
        let current = crate::controllers::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "get_workspace_worker_class",
            serde_json::json!({}),
        )
        .await;
        let http_response = request
            .get("/api/workspace/worker-class")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await;
        http_response.assert_status_ok();
        assert_eq!(tool_result_json(&current), http_response.json::<Value>());
        assert_eq!(tool_result_json(&current)["worker_class"], "shared");
        let read_key =
            crate::requests::fixtures::issue_member_key(&request, &ctx, tenant.tenant_id).await;
        for (_id, name, arguments) in [
            (
                4,
                "update_workspace_worker_class",
                json!({"worker_class":"shared"}),
            ),
            (5, "delete_workspace_worker_class", json!({})),
        ] {
            let denied = crate::controllers::mcp::call_tool(
                &request,
                &session,
                &read_key,
                name,
                arguments.clone(),
            )
            .await;
            assert_eq!(denied["result"]["isError"], true);
        }
        let reset = crate::controllers::mcp::call_tool(
            &request,
            &session,
            &tenant.api_key,
            "delete_workspace_worker_class",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(tool_result_json(&reset)["deleted"], true);
        request
            .get("/api/workspace/worker-class")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let absent = crate::controllers::mcp::call_tool(
            &request,
            &session,
            &read_key,
            "get_workspace_worker_class",
            serde_json::json!({}),
        )
        .await;
        assert_eq!(absent["result"]["isError"], true);
    })
    .await;
}

/// The get, update and delete tools of each per-workspace setting advertise `workspace_id`.
#[tokio::test]
async fn per_workspace_setting_tools_all_accept_a_workspace_selector() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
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
        for setting in ["embedding_provider", "worker_class"] {
            for verb in ["get", "update", "delete"] {
                let name = format!("{verb}_workspace_{setting}");
                let tool = tools
                    .iter()
                    .find(|tool| tool["name"] == name.as_str())
                    .unwrap_or_else(|| panic!("{name} is advertised"));
                assert!(
                    tool["inputSchema"]["properties"]["workspace_id"].is_object(),
                    "{name} must accept workspace_id"
                );
            }
        }
    })
    .await;
}
