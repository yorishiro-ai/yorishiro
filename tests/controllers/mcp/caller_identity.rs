use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant, issue_access_key};

use super::*;

#[tokio::test]
async fn mcp_caller_identity_matches_rest_without_secrets() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = issue_access_key(&ctx, tenant.workspace_id, tenant.owner_id).await;
        let session = initialize(&request).await;
        let rest = request
            .get("/api/caller-identity")
            .add_header("Authorization", format!("Bearer {key}"))
            .await;
        assert_eq!(rest.status_code(), StatusCode::OK);
        let result = mcp_call(
            &request,
            &session,
            &key,
            2,
            "tools/call",
            json!({"name":"get_caller_identity","arguments":{}}),
        )
        .await;
        let identity = tool_result_json(&result);
        assert_eq!(identity, rest.json::<Value>());
        assert_eq!(identity["identity_kind"], "user");
        assert_eq!(
            identity["yrn"],
            format!("yrn:iam:{}:root", identity["tenant_id"].as_str().unwrap())
        );
        assert!(identity.get("workspace_access").is_none());
        assert_ne!(identity["workspace_name"].as_str().unwrap(), "");
        assert_ne!(identity["tenant_name"].as_str().unwrap(), "");
        assert!(!result.to_string().contains(&key));
        assert!(!result.to_string().contains("key_hash"));
        assert_eq!(identity["tenant_root"], true);
        let inventory = mcp_call(&request, &session, &key, 3, "tools/list", json!({})).await;
        assert!(
            tool_inventory(&inventory)
                .iter()
                .all(|tool| tool["name"] != "capabilities")
        );
    })
    .await;
}

#[tokio::test]
async fn viewer_discovery_agrees_across_login_rest_and_mcp() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator_key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id).await;
        let sibling = request
            .post("/api/workspaces")
            .add_header("Authorization", format!("Bearer {administrator_key}"))
            .json(&json!({"resource_tags":{"Name":format!("private-{}", Uuid::new_v4())}}))
            .await;
        assert_eq!(sibling.status_code(), StatusCode::CREATED);
        let sibling_id = sibling.json::<Value>()["workspace_id"].as_str().unwrap().to_owned();
        let user = crate::requests::fixtures::create_member(&request, &ctx, tenant.tenant_id, "viewer-discovery").await;
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {administrator_key}"))
            .json(&json!({"name":"viewer-discovery", "document":{"Version":"2012-10-17","Statement":[{
                "Effect":"Allow", "Action":["workspace:ListWorkspaces", "workspace:DiscoverWorkspaces"],
                "Resource":[format!("yrn:tenant:{}", tenant.tenant_id)]
            }, {
                "Effect":"Allow", "Action":["workspace:GetWorkspace"],
                "Resource":[format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id)]
            }]}})).await;
        policy.assert_status(StatusCode::CREATED);
        let policy_id = policy.json::<Value>()["policy_id"].as_str().unwrap().to_owned();
        let key = issue_access_key(&ctx, tenant.workspace_id, user.id).await;
        let discovery_key = crate::requests::fixtures::try_issue_login(
            &ctx.db, tenant.tenant_id, Some(user.id)).await.unwrap().plaintext;
        let session = initialize(&request).await;
        let denied = mcp_call(
            &request,
            &session,
            &discovery_key,
            2,
            "tools/call",
            json!({"name":"discover_workspaces","arguments":{}}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        let identity = mcp_call(&request, &session, &discovery_key, 3, "tools/call",
            json!({"name":"get_caller_identity","arguments":{}})).await;
        assert_eq!(tool_result_json(&identity)["user_id"], user.id.to_string());
        request.put(&format!("/api/users/{}/policies/{policy_id}", user.id))
            .add_header("Authorization", format!("Bearer {administrator_key}"))
            .await.assert_status(StatusCode::NO_CONTENT);
        let discovered = mcp_call(
            &request,
            &session,
            &discovery_key,
            4,
            "tools/call",
            json!({"name":"discover_workspaces","arguments":{}}),
        )
        .await;
        assert_ne!(discovered["result"]["isError"], true, "{discovered}");
        let candidates = tool_result_json(&discovered);
        assert_eq!(candidates.as_array().unwrap().len(), 1);
        assert_eq!(
            candidates[0]["workspace_id"],
            tenant.workspace_id.to_string()
        );
        let listed = request
            .get("/api/workspaces")
            .add_header("Authorization", format!("Bearer {discovery_key}"))
            .await;
        assert_eq!(listed.status_code(), StatusCode::OK);
        let listed = listed.json::<Value>();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert_eq!(listed[0]["workspace_id"], candidates[0]["workspace_id"]);
        request
            .get(&format!("/api/workspaces/{sibling_id}"))
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::NOT_FOUND);
        let login = request
            .post("/auth/tenant/login")
            .json(&json!({
                "tenant_id": tenant.tenant_id,
                "user_name": user.user_name,
                "password": "hunter2-hunter2"
            }))
            .await;
        assert_eq!(login.status_code(), StatusCode::OK, "{}", login.text());
        assert_eq!(
            login.json::<Value>()["tenant_id"],
            tenant.tenant_id.to_string()
        );
        assert!(!candidates.to_string().contains(&sibling_id));
    })
    .await;
}

#[tokio::test]
async fn an_object_result_is_structured_content_and_a_list_stays_text() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = issue_access_key(&ctx, tenant.workspace_id, tenant.owner_id).await;
        let session = initialize(&request).await;
        let identity = call_tool(&request, &session, &key, "get_caller_identity", json!({})).await;
        assert_eq!(
            identity["result"]["structuredContent"]["tenant_id"],
            tenant.tenant_id.to_string(),
            "{identity}"
        );
        assert!(identity["result"]["content"][0]["text"].is_string());
        let list = call_tool(&request, &session, &key, "list_schemas", json!({})).await;
        assert_ne!(list["result"]["isError"], true, "{list}");
        assert!(list["result"].get("structuredContent").is_none(), "{list}");
        assert!(list["result"]["content"][0]["text"].is_string());
    })
    .await;
}

/// The bridge does not pass the client's `Accept-Encoding` to the inner REST call, so gzip negotiation cannot break its JSON reader.
#[tokio::test]
async fn an_accept_encoding_header_does_not_break_the_bridge() {
    // Compression is off by default; this test needs it on to exercise the header path.
    let overrides = [(
        "server.middlewares.compression.enable",
        serde_json::json!(true),
    )];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let response = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Accept-Encoding", "gzip")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .add_header("MCP-Session-Id", session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_caller_identity","arguments":{}}}))
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{}",
            response.text()
        );
        let body = rpc_body(&response.text());
        assert!(body.get("error").is_none(), "{body}");
        let identity = tool_result_json(&body);
        assert_eq!(
            identity["tenant_id"],
            serde_json::json!(tenant.tenant_id.to_string()),
            "{identity}"
        );
    })
    .await;
}
