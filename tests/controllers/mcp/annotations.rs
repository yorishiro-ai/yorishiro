use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::controllers::mcp::tool_name_for_operation;
use yorishiro::models::iam::policy::Action;

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

use super::{documented_operations, initialize, mcp_call, tool_inventory};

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
        let actions: std::collections::HashMap<_, _> = documented_operations(&spec)
            .filter_map(|(id, _)| Some((tool_name_for_operation(id), Action::from_name(id)?)))
            .collect();
        let mut matched = 0;
        for tool in tools {
            let name = tool["name"].as_str().unwrap();
            let annotations = &tool["annotations"];
            assert!(!annotations["title"].as_str().unwrap().is_empty(), "{name}");
            for hint in ["readOnlyHint", "destructiveHint", "idempotentHint"] {
                assert!(annotations[hint].is_boolean(), "{name}: {hint}");
            }
            // openWorldHint is left at the specification's default unless a tool proves otherwise.
            assert!(
                annotations
                    .get("openWorldHint")
                    .is_none_or(Value::is_boolean),
                "{name}: openWorldHint"
            );
            if let Some(action) = actions.get(name) {
                matched += 1;
                assert_eq!(annotations["readOnlyHint"], action.is_read_only(), "{name}");
            }
        }
        assert!(matched > 30, "only {matched} REST operations matched");
        let search = tools
            .iter()
            .find(|tool| tool["name"] == "search_entities")
            .unwrap();
        assert_ne!(search["annotations"]["openWorldHint"], false);
        for (name, read_only, destructive, idempotent) in [
            ("preview_migration", true, false, true),
            ("simulate_principal_policy", true, false, true),
            ("list_failed_embeddings", true, false, true),
            ("list_entity_page", true, false, true),
            ("retry_failed_embeddings", false, true, false),
            ("preview_delete_workspace", true, false, true),
            ("delete_workspace", false, true, false),
            ("record_entity_reference", false, false, false),
            ("record_schema_trial", false, false, false),
            ("record_entity_retention", false, true, false),
            ("get_entity_retention", true, false, true),
            ("list_retention_candidates", true, false, true),
            ("preview_delete_entity", true, false, true),
            ("preview_delete_entity_version", true, false, true),
            ("preview_undo_migration_job", true, false, true),
            ("list_schema_trials", true, false, true),
            ("decide_schema_trial", false, true, false),
            ("patch_entity", false, true, false),
            ("patch_each_entity", false, true, false),
            ("create_access_key", false, false, false),
            ("create_entity", false, false, false),
            ("create_policy_version", false, true, false),
            ("create_schema", false, true, false),
            #[cfg(feature = "enterprise")]
            ("create_marketplace_review", false, true, false),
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
        assert!(text.contains("patch_entity"), "{fill}");
        assert!(!text.contains("update_entity"), "{fill}");

        let permissions = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            6,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": "memory_operation"}}),
        )
        .await;
        let text = permissions["result"]["messages"][0]["content"]["text"]
            .as_str()
            .expect("text");
        assert!(text.contains("entity:RecordEntityReference"), "{permissions}");
        assert!(!text.contains("DeleteEntity"), "{permissions}");
        assert!(!text.contains("iam:"), "{permissions}");

        let unknown = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            7,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": "root"}}),
        )
        .await;
        assert!(unknown["error"].is_object(), "{unknown}");
    })
    .await;
}

/// `tools/list` pages by cursor: each page is bounded, pages do not overlap, and a bad cursor is refused.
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
                !tools.is_empty() && tools.len() <= 32,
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
        assert!(pages > 1, "inventory fits one page");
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

/// The documents the prompt prints must be accepted as policies, with only the workspace statement narrowed to one workspace.
#[tokio::test]
async fn recommended_permission_documents_are_accepted_as_policies() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let root =
            crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, tenant.owner_id)
                .await;
        let session = initialize(&request).await;
        for (index, profile) in ["memory_operation", "template_reader"]
            .into_iter()
            .enumerate()
        {
            let got = mcp_call(
                &request,
                &session,
                &tenant.api_key,
                10 + i64::try_from(index).unwrap(),
                "prompts/get",
                json!({"name": "recommended_permissions", "arguments": {"profile": profile}}),
            )
            .await;
            let text = got["result"]["messages"][0]["content"]["text"]
                .as_str()
                .expect("text");
            let start = text.find(&format!("{profile}:\n")).unwrap() + profile.len() + 2;
            let mut document: Value =
                serde_json::from_str(text[start..].trim()).expect("a policy document");
            let create = |name: &str, document: &Value| {
                request
                    .post("/api/policies")
                    .add_header("Authorization", format!("Bearer {root}"))
                    .json(&json!({"name": name, "document": document}))
            };
            create(profile, &document)
                .await
                .assert_status(axum::http::StatusCode::CREATED);
            let workspace_yrn =
                format!("yrn:workspace:{}:{}", tenant.tenant_id, tenant.workspace_id);
            let statements = document["Statement"].as_array_mut().unwrap();
            for statement in statements.iter_mut() {
                let workspace_scoped = statement["Action"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(Action::parse)
                    .all(|action| !action.is_tenant_scoped());
                if workspace_scoped {
                    statement["Resource"] = json!(workspace_yrn);
                }
            }
            create(&format!("{profile}-narrowed"), &document)
                .await
                .assert_status(axum::http::StatusCode::CREATED);
        }

        let wrong = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            20,
            "prompts/get",
            json!({"name": "recommended_permissions", "arguments": {"profile": 7}}),
        )
        .await;
        assert!(wrong["error"].is_object(), "{wrong}");
    })
    .await;
}
