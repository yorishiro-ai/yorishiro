pub(crate) use crate::controllers::mcp::{initialize, mcp_call, tool_inventory, tool_result_json};

use std::collections::HashSet;

use yorishiro::controllers::mcp::tool_name_for_operation;
use yorishiro::models::iam::policy::{Action, Service};

#[tokio::test]
async fn tool_names_match_the_policy_action_catalog() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = crate::requests::fixtures::TestTenant::new(&request, &ctx).await;
        let session = initialize(&request, &tenant.api_key).await;
        let response = mcp_call(
            &request,
            &session,
            &tenant.api_key,
            2,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
        assert!(response["result"]["nextCursor"].is_null(), "{response}");
        // Only a tool with a workspace-scoped action takes the selector.
        for (name, selects) in [
            ("get_entity", true),
            ("get_caller_identity", true),
            ("list_groups", false),
        ] {
            let tool = tool_inventory(&response)
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(
                tool["inputSchema"]["properties"]
                    .get("workspace_id")
                    .is_some(),
                selects,
                "{name}"
            );
        }
        let tools: Vec<rmcp::model::Tool> = tool_inventory(&response)
            .iter()
            .cloned()
            .map(|tool| serde_json::from_value(tool).unwrap())
            .collect();
        crate::controllers::mcp::assert_inventory_contract("mounted", &tools);
        let names: HashSet<_> = tools
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        let mut expected = HashSet::new();
        for action in Action::ALL {
            if action.service() == Service::Compute {
                continue; // Compute actions currently authorize model operations only.
            }
            let tool = tool_name_for_operation(action.name());
            assert!(expected.insert(tool), "duplicate tool name for {action:?}");
        }
        expected.insert("get_caller_identity".to_owned());
        // Exact-version selectors authorize as GetSchema and ListSchemas.
        expected.insert("get_schema_version".to_owned());
        expected.insert("list_schema_versions".to_owned());
        // Deleting one schema version authorizes as DeleteSchema.
        expected.insert("delete_schema_version".to_owned());
        // Following a fork authorizes as UpdateSchemaFork.
        expected.insert("follow_schema_fork".to_owned());
        // Reading many records' reference summaries authorizes as GetEntityReferenceSummary.
        expected.insert("list_entity_reference_summaries".to_owned());
        // Trials authorize as RecordEntityReference, GetSchema and UpdateSchema.
        expected.insert("record_schema_trial".to_owned());
        // Retention authorizes as UpdateEntity, GetEntity and ListEntities.
        expected.insert("record_entity_retention".to_owned());
        expected.insert("get_entity_retention".to_owned());
        expected.insert("list_retention_candidates".to_owned());
        // The previews authorize as GetEntity, GetEntityVersion and GetMigrationJob.
        expected.insert("preview_delete_entity".to_owned());
        expected.insert("preview_delete_entity_version".to_owned());
        expected.insert("preview_undo_migration_job".to_owned());
        expected.insert("list_schema_trials".to_owned());
        expected.insert("decide_schema_trial".to_owned());
        // The stale report is a filtered relation listing.
        expected.insert("list_stale_relations".to_owned());
        // Listing failed embeddings authorizes as ListEntities.
        expected.insert("list_failed_embeddings".to_owned());
        // A page of the entity listing authorizes as ListEntities.
        expected.insert("list_entity_page".to_owned());
        expected.insert("observe_workspace_inbox".to_owned());
        // Batch reads authorize as GetEntity, the cross search and its health report as SearchEntities.
        expected.insert("get_entities".to_owned());
        expected.insert("search_entities_across".to_owned());
        expected.insert("get_embedding_health".to_owned());
        // Scene arrivals authorize as RecordEntityReference and GetEntityReferenceSummary.
        expected.insert("record_scene_arrival".to_owned());
        expected.insert("get_scene_arrival_summary".to_owned());
        // A draft comparison authorizes as GetEntity.
        expected.insert("preview_entity_thinning".to_owned());
        // Retrying them authorizes as ReindexWorkspace.
        expected.insert("retry_failed_embeddings".to_owned());
        // The deletion preview authorizes as GetWorkspace.
        expected.insert("preview_delete_workspace".to_owned());
        // A bulk patch authorizes as UpdateEntity.
        expected.insert("bulk_patch_entities".to_owned());
        expected.insert("patch_each_entity".to_owned());
        // The merge patch authorizes as UpdateEntity.
        expected.insert("patch_entity".to_owned());
        assert_eq!(names, expected);
    })
    .await;
}
