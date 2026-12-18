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

/// `tools/list` pages by cursor: each page is bounded, a cursor resumes after its tool, pages do not overlap, and a bad cursor is refused.
#[tokio::test]
async fn tools_list_pages_by_cursor_without_gaps() {
    boot_request::<App, _, _>(|request, ctx| async move {
        #[cfg(feature = "enterprise")]
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let mut names = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let params = cursor
                .as_ref()
                .map_or_else(|| json!({}), |c| json!({ "cursor": c }));
            let page = super::mcp_page(&request, &session, &auth, 2, "tools/list", params).await;
            let tools = tool_inventory(&page);
            assert!(
                !tools.is_empty() && tools.len() <= 200,
                "page of {}",
                tools.len()
            );
            names.extend(
                tools
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap().to_owned()),
            );
            pages += 1;
            cursor = page["result"]["nextCursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert!(pages >= 1);
        // A cursor resumes after the named tool.
        let after = super::mcp_page(
            &request,
            &session,
            &auth,
            4,
            "tools/list",
            json!({"cursor": format!("tools:{}", names[0])}),
        )
        .await;
        assert_eq!(tool_inventory(&after)[0]["name"], names[1]);
        let mut sorted = names.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted, names, "pages overlap or are unordered");

        let bad = request
            .post("/mcp")
            .add_header("Accept", "application/json, text/event-stream")
            .add_header("MCP-Session-Id", &session)
            .add_header("MCP-Protocol-Version", "2025-03-26")
            .add_header("Authorization", &auth)
            .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"cursor":"nope"}}))
            .await;
        assert!(
            bad.text().contains("invalid tools cursor"),
            "{}",
            bad.text()
        );
    })
    .await;
}
