use crate::controllers::mcp::rpc_body;
use axum::http::StatusCode;
use serde_json::json;
use yorishiro::App;

/// Listing spans the permitted workspaces, but search needs one selected workspace, so the initialize guidance must not describe them as one behaviour.
#[tokio::test]
async fn initialize_guidance_requires_a_selected_workspace_for_search() {
    use crate::requests::boot_request;

    boot_request::<App, _, _>(|request, _ctx| async move {
        let response = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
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
