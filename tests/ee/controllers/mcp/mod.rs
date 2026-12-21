mod embedding;
mod entity_columns;
mod origin;
mod schema_forks;
mod worker_class;

pub(crate) use crate::controllers::mcp::{
    initialize, mcp_call, provider_tools_keep_secrets_private_and_match_rest, tool_inventory,
    tool_result_json,
};

use std::collections::HashSet;

use yorishiro::controllers::mcp::{community_tool_router, tool_name_for_operation};
use yorishiro::edition::ee::controllers::mcp::tool_router;
use yorishiro::models::iam::policy::{Action, Service};

#[test]
fn enterprise_inventory_contract_is_disjoint_and_contains_community() {
    let community = community_tool_router().list_all();
    let enterprise = tool_router().list_all();
    let full =
        yorishiro::controllers::mcp::compose_tool_routers([community_tool_router(), tool_router()])
            .list_all();
    let community_names: HashSet<_> = community.iter().map(|tool| &tool.name).collect();
    let enterprise_names: HashSet<_> = enterprise.iter().map(|tool| &tool.name).collect();
    let full_names: HashSet<_> = full.iter().map(|tool| &tool.name).collect();
    crate::controllers::mcp::assert_inventory_contract("enterprise", &enterprise);
    assert!(community_names.is_disjoint(&enterprise_names));
    let expected_full_names: HashSet<_> =
        community_names.union(&enterprise_names).copied().collect();
    assert_eq!(full_names, expected_full_names);
}

#[tokio::test]
async fn tool_names_match_the_policy_action_catalog() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let session = initialize(&request).await;
        let response = mcp_call(
            &request,
            &session,
            "",
            2,
            "tools/list",
            serde_json::json!({}),
        )
        .await;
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
        // The merge patch authorizes as UpdateEntity.
        expected.insert("patch_entity".to_owned());
        assert_eq!(names, expected);
    })
    .await;
}
