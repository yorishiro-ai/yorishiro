use crate::controllers::mcp::{documented_operations, initialize, mcp_call, tool_inventory};
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use serde_json::{Value, json};
use yorishiro::App;
use yorishiro::controllers::mcp::tool_name_for_operation;
use yorishiro::models::iam::policy::Action;

#[tokio::test]
async fn advertised_tool_annotations_agree_with_rest_actions() {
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
