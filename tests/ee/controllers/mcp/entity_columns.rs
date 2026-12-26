use serde_json::{Value, json};
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

use super::*;

#[tokio::test]
async fn entity_column_tools_match_rest_and_enforce_write_scope() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let saved = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "update_workspace_entity_columns", serde_json::json!({"entity_type":"note","columns":["title","body"]})).await;
        assert_eq!(tool_result_json(&saved), json!({"workspace_id":tenant.workspace_id,"entity_type":"note","columns":["title","body"]}));
        let listed = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "list_workspace_entity_columns", serde_json::json!({})).await;
        let http_response = request.get("/api/workspace/entity-columns").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        http_response.assert_status_ok();
        assert_eq!(tool_result_json(&listed), http_response.json::<Value>());
        let invalid = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "update_workspace_entity_columns", serde_json::json!({"entity_type":"note","columns":["title","title"]})).await;
        assert_eq!(invalid["result"]["isError"], true);
        let read_key = crate::requests::fixtures::create_key(&ctx.db, tenant.workspace_id, Some(crate::requests::fixtures::create_iam_reader(&request, &ctx, tenant.tenant_id).await)).await.unwrap().plaintext;
        for (_id, name, arguments) in [
            (5, "update_workspace_entity_columns", json!({"entity_type":"note","columns":[]})),
            (6, "delete_workspace_entity_columns", json!({"entity_type":"note"})),
        ] {
            let denied = crate::controllers::mcp::call_tool(&request, &session, &read_key, name, arguments.clone()).await;
            assert_eq!(denied["result"]["isError"], true);
        }
        let unchanged = crate::controllers::mcp::call_tool(&request, &session, &read_key, "list_workspace_entity_columns", serde_json::json!({})).await;
        assert_eq!(tool_result_json(&unchanged), tool_result_json(&listed));
        let reset = crate::controllers::mcp::call_tool(&request, &session, &tenant.api_key, "delete_workspace_entity_columns", serde_json::json!({"entity_type":"note"})).await;
        assert_eq!(tool_result_json(&reset)["deleted"], true);
        request.get("/api/workspace/entity-columns").add_header("Authorization", format!("Bearer {}", tenant.api_key)).await.assert_json(&json!([]));
    }).await;
}
