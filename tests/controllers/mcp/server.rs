use crate::controllers::mcp::rpc_body;
use axum::http::StatusCode;
use serde_json::json;
use yorishiro::App;

/// Listing spans the permitted workspaces, but search needs one selected workspace, so the initialize guidance must not describe them as one behaviour.
#[tokio::test]
async fn initialize_guidance_requires_a_selected_workspace_for_search() {
    use crate::requests::boot_request;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize"}))
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
        let response = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "yorishiro-test", "version": "1.0" }
                }
            }))
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        let body = rpc_body(&response.text());
        let instructions = body["result"]["instructions"]
            .as_str()
            .expect("initialize reports its guidance");
        assert!(
            instructions.contains("search_entities needs one selected workspace"),
            "guidance must separate search from cross-workspace listing: {instructions}"
        );
    })
    .await;
}

/// `/mcp` and the OAuth pages are mounted after Loco's middleware, which therefore does not reach them.
#[tokio::test]
async fn the_mcp_mount_sends_the_configured_secure_headers() {
    use yorishiro::App;

    let overrides = [
        (
            "server.middlewares.secure_headers",
            json!({"enable": true, "preset": "empty",
                "overrides": {"Strict-Transport-Security": "max-age=31536000"}}),
        ),
        (
            "settings.mcp.oauth",
            json!({"origin": "https://yorishiro.example"}),
        ),
    ];
    crate::requests::boot_request_with::<App, _, _>(&overrides, |request, _ctx| async move {
        for path in ["/mcp", "/auth/mcp/authorize.js"] {
            let response = request.get(path).await;
            assert_eq!(
                response
                    .headers()
                    .get("strict-transport-security")
                    .and_then(|value| value.to_str().ok()),
                Some("max-age=31536000"),
                "{path}"
            );
        }
    })
    .await;
}
