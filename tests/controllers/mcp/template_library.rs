use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

use super::*;

#[tokio::test]
async fn template_library_mutations_match_rest_and_remain_tenant_owned() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let tenant_admin_key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let session = initialize(&request).await;
        let created = mcp_call(&request, &session, &tenant_admin_key, 2, "tools/call",
            json!({"name":"create_template_library_item","arguments":{"title":format!("mcp-template-{}",Uuid::now_v7()),"definition":{"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}}}})).await;
        let created = tool_result_json(&created);
        let id = created["template_id"].as_str().unwrap();
        let updated = mcp_call(&request, &session, &tenant_admin_key, 3, "tools/call",
            json!({"name":"update_template_library_item","arguments":{"template_id":id,"description":"updated through MCP","resource_tags":{"Name":"private"}}})).await;
        let rest = request.get(&format!("/api/template-library/{id}")).add_header("Authorization", format!("Bearer {tenant_admin_key}")).await;
        rest.assert_status_ok();
        assert_eq!(tool_result_json(&updated), rest.json::<Value>());
        assert_eq!(tool_result_json(&updated)["resource_tags"], json!({"Name":"private"}));
        let omitted = call_tool(&request, &session, &tenant_admin_key,
            "update_template_library_item", json!({"template_id":id,"categories":["kept"]})).await;
        assert_eq!(tool_result_json(&omitted)["description"], "updated through MCP");
        let cleared = call_tool(&request, &session, &tenant_admin_key,
            "update_template_library_item", json!({"template_id":id,"description":null})).await;
        let cleared = tool_result_json(&cleared);
        assert!(cleared["description"].is_null());
        assert_eq!(cleared["categories"], json!(["kept"]));
        let fork = mcp_call(&request, &session, &tenant_admin_key, 4, "tools/call",
            json!({"name":"fork_template_library_item","arguments":{"template_id":id,"title":format!("fork-{}",Uuid::now_v7())}})).await;
        let fork = tool_result_json(&fork);
        assert_ne!(fork["template_id"], created["template_id"]);
        assert_eq!(fork["resource_tags"], json!({}));
        let service = crate::requests::fixtures::issue_member_key(&request, &ctx, tenant.tenant_id).await;
        let denied = mcp_call(&request, &session, &service, 5, "tools/call",
            json!({"name":"delete_template_library_item","arguments":{"template_id":id}})).await;
        assert_eq!(denied["result"]["isError"], true);
        let deleted = mcp_call(&request, &session, &tenant_admin_key, 6, "tools/call",
            json!({"name":"delete_template_library_item","arguments":{"template_id":id}})).await;
        assert_eq!(tool_result_json(&deleted)["deleted"], true);
        let rest = request.get(&format!("/api/template-library/{id}")).add_header("Authorization", format!("Bearer {tenant_admin_key}")).await;
        rest.assert_status(StatusCode::NOT_FOUND);
        let rest = request.get(&format!("/api/template-library/{}",fork["template_id"].as_str().unwrap())).add_header("Authorization", format!("Bearer {tenant_admin_key}")).await;
        rest.assert_status_ok();
    }).await;
}
