use crate::controllers::mcp::{
    call_tool, documented_operations, initialize, mcp_call, rpc_body, tool_inventory,
    tool_result_json,
};
use crate::requests::fixtures::issue_access_key;
use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::controllers::mcp::tool_name_for_operation;

/// REST operations that are not tools, each with the reason. Everything else is reachable from both entrances.
const REST_ONLY: &[(&str, &str)] = &[
    ("Signup", "creates a tenant before any credential exists"),
    ("Setup", "first-run setup before any credential exists"),
    (
        "GetSetupStatus",
        "first-run setup before any credential exists",
    ),
    ("RootLogin", "takes a password"),
    ("TenantLogin", "takes a password"),
    ("WebRootLogin", "takes a password and sets a cookie"),
    ("WebTenantLogin", "takes a password and sets a cookie"),
    ("WebLogout", "clears a cookie"),
    (
        "Logout",
        "ends the session that makes the call; an MCP session ends with the transport",
    ),
    (
        "ExchangeAccessToken",
        "trades a long-term key for a session",
    ),
    ("CliBrowserLogin", "browser page"),
    ("ApproveCliLogin", "browser approval"),
    (
        "ExchangeCliLoginCode",
        "trades a one-time code for a session",
    ),
    ("AuthorizeOAuth", "browser redirect"),
    ("HandleOAuthCallback", "browser redirect"),
    ("GetOAuthStatus", "browser sign-in"),
    ("RegisterComputeNode", "compute node protocol"),
    ("RenewComputeNode", "compute node protocol"),
    ("RejoinComputeNode", "compute node protocol"),
    ("StopComputeNode", "compute node protocol"),
    ("RemoveComputeNode", "compute node protocol"),
    ("GetComputeNode", "compute node protocol"),
    ("FindReindexChunk", "compute node protocol"),
    ("ClaimReindexChunk", "compute node protocol"),
    ("SubmitReindexChunk", "compute node protocol"),
    ("FailReindexChunk", "compute node protocol"),
    (
        "DeleteSchemaVersion",
        "the MCP tool delete_schema deletes one version when it is given `version`",
    ),
    ("get_auth_cli_login_js", "browser page script"),
    ("post_api_stripe_webhook", "called by Stripe"),
];

/// Tools whose REST description differs on purpose, because one MCP tool takes an argument that REST splits into another operation.
const DESCRIPTION_DIFFERS: &[(&str, &str)] = &[];

#[tokio::test]
async fn rest_operations_and_mcp_tools_share_names_and_descriptions() {
    boot_request::<App, _, _>(|request, ctx| async move {
        #[cfg(feature = "enterprise")]
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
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
        let spec = request.get("/docs/openapi.json").await.json::<Value>();
        let operations: std::collections::BTreeMap<_, _> = documented_operations(&spec)
            .map(|(id, operation)| (tool_name_for_operation(id), (id, operation)))
            .collect();
        let mut problems = Vec::new();
        let mut paired = std::collections::BTreeSet::new();
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            match operations.get(name) {
                None => problems.push(format!("tool {name} has no REST operation")),
                Some(&(id, operation)) => {
                    paired.insert(id);
                    let description = operation["description"].as_str();
                    let differs = DESCRIPTION_DIFFERS.iter().any(|(tool, _)| *tool == name);
                    if differs != (description != tool["description"].as_str()) {
                        problems.push(format!(
                            "{name}: REST {description:?} / MCP {:?}",
                            tool["description"].as_str()
                        ));
                    }
                }
            }
        }
        // A tool can only fill a path parameter that its input schema names.
        for (path, item) in spec["paths"].as_object().unwrap() {
            for operation in item.as_object().unwrap().values() {
                let Some(id) = operation["operationId"].as_str() else {
                    continue;
                };
                let name = tool_name_for_operation(id);
                let Some(tool) = listed["result"]["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|tool| tool["name"] == name.as_str())
                else {
                    continue;
                };
                for parameter in path.split('{').skip(1) {
                    let parameter = parameter.split('}').next().unwrap();
                    if tool["inputSchema"]["properties"][parameter].is_null() {
                        problems.push(format!("{name}: no input for {{{parameter}}} in {path}"));
                    }
                }
            }
        }
        for &(id, _) in operations.values() {
            let allowed = REST_ONLY.iter().any(|(rest_only, _)| *rest_only == id);
            if !paired.contains(id) && !allowed {
                problems.push(format!(
                    "REST operation {id} has no MCP tool and is not listed as REST only"
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "{} problems:\n{}",
            problems.len(),
            problems.join("\n")
        );
    })
    .await;
}

#[tokio::test]
async fn a_null_page_argument_is_absent_for_bridged_tools() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let listed = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "list_schemas",
            serde_json::json!({"limit":null,"offset":null}),
        )
        .await;
        assert_ne!(listed["result"]["isError"], true, "{listed}");
        assert!(tool_result_json(&listed).is_array());
    })
    .await;
}

/// `disable_tenant` is a REST operation that answers 204, so the bridge must render an empty result instead of trying to parse an empty body as JSON.
#[tokio::test]
async fn disable_tenant_over_mcp_reports_an_empty_result() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let result = call_tool(
            &request,
            &session,
            &tenant.api_key,
            "disable_tenant",
            serde_json::json!({"confirmed_tenant_id": tenant.tenant_id}),
        )
        .await;
        assert_eq!(tool_result_json(&result), json!({}));
    })
    .await;
}

#[tokio::test]
async fn an_object_result_is_structured_content_and_a_list_stays_text() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let key = issue_access_key(&ctx, tenant.workspace_id, tenant.owner_id).await;
        let session = initialize(&request, &tenant.api_key).await;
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
        let session = initialize(&request, &tenant.api_key).await;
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
