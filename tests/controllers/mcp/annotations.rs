use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::models::iam::policy::{AccessLevel, Action};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

use super::{initialize, mcp_call, tool_inventory};

#[tokio::test]
async fn advertised_tool_annotations_agree_with_rest_actions() {
    boot_request::<App, _, _>(|request, ctx| async move {
        #[cfg(feature = "enterprise")]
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
        let spec = request.get("/docs/openapi.json").await.json::<Value>();
        let mut matched = 0;
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let annotations = &tool["annotations"];
            assert!(!annotations["title"].as_str().unwrap().is_empty(), "{name}");
            for hint in ["readOnlyHint", "destructiveHint", "idempotentHint"] {
                assert!(annotations[hint].is_boolean(), "{name}: {hint}");
            }
            let id: String = name
                .split('_')
                .map(|word| {
                    let (first, rest) = word.split_at(1);
                    first.to_ascii_uppercase() + rest
                })
                .collect();
            if let Some(action) = Action::from_name(&id)
                && spec["paths"].as_object().unwrap().values().any(|path| {
                    path.as_object()
                        .unwrap()
                        .values()
                        .any(|operation| operation["operationId"] == id)
                })
            {
                matched += 1;
                assert_eq!(
                    annotations["readOnlyHint"],
                    matches!(action.access_level(), AccessLevel::List | AccessLevel::Read),
                    "{name}"
                );
            }
        }
        assert!(matched > 30, "only {matched} REST operations matched");
        for (name, read_only, destructive, idempotent) in [
            ("preview_migration", true, false, true),
            ("simulate_principal_policy", true, false, true),
            ("create_access_key", false, false, false),
            ("undo_migration_job", false, true, false),
            ("disable_tenant", false, true, false),
            #[cfg(feature = "enterprise")]
            ("preview_schema_merge", true, false, true),
            #[cfg(feature = "enterprise")]
            ("apply_schema_merge", false, true, false),
        ] {
            let tool = tools
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            let annotations = &tool["annotations"];
            assert_eq!(annotations["readOnlyHint"], read_only, "{name}");
            assert_eq!(annotations["destructiveHint"], destructive, "{name}");
            assert_eq!(annotations["idempotentHint"], idempotent, "{name}");
        }
    })
    .await;
}

#[tokio::test]
async fn initialize_names_this_server_not_the_library() {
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
        let body = super::rpc_body(&response.text());
        let info = &body["result"]["serverInfo"];
        assert_eq!(info["name"], "yorishiro", "{body}");
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(info["title"], "Yorishiro");
    })
    .await;
}

#[tokio::test]
async fn the_prompts_are_listed_and_filled() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let listed = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "prompts/list",
            json!({}),
        )
        .await;
        let prompts = listed["result"]["prompts"].as_array().expect("prompts");
        assert!(
            prompts
                .iter()
                .any(|prompt| prompt["name"] == "design_schema"),
            "{listed}"
        );

        let got = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            3,
            "prompts/get",
            json!({"name": "design_schema", "arguments": {"purpose": "a reading list"}}),
        )
        .await;
        let text = got["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("a reading list"), "{got}");

        let missing = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            4,
            "prompts/get",
            json!({"name": "design_schema", "arguments": {}}),
        )
        .await;
        assert!(missing["error"].is_object(), "{missing}");

        let fill = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            5,
            "prompts/get",
            json!({"name": "fill_missing_fields"}),
        )
        .await;
        let text = fill["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("get_entity_drift"), "{fill}");
        assert!(text.contains("update_entity"), "{fill}");
    })
    .await;
}
