//! The enterprise MCP policy: which tools select a workspace, and that all of its own need a licence.

use std::sync::Arc;

use crate::controllers::mcp::McpToolPolicy;
use crate::controllers::mcp::policy::action_for_tool;
use crate::models::iam::policy::{Action, Service};

struct ManagementToolPolicy;

/// Enterprise tools outside the marketplace. They select a workspace like the community ones do.
const ENTERPRISE_WORKSPACE_TOOLS: &[&str] = &[
    "apply_schema_merge",
    "create_schema_fork",
    "delete_schema_fork",
    "delete_workspace_embedding_provider",
    "delete_workspace_entity_columns",
    "delete_workspace_worker_class",
    "follow_schema_fork",
    "get_schema_fork",
    "get_workspace_embedding_provider",
    "get_workspace_worker_class",
    "list_schema_forks",
    "list_schema_upstream_changes",
    "list_workspace_entity_columns",
    "preview_schema_merge",
    "update_schema_fork",
    "update_workspace_embedding_provider",
    "update_workspace_entity_columns",
    "update_workspace_worker_class",
];

impl McpToolPolicy for ManagementToolPolicy {
    fn accepts_workspace_selection(&self, name: &str) -> bool {
        crate::controllers::mcp::policy::workspace_selection_tool(name)
            || ENTERPRISE_WORKSPACE_TOOLS.contains(&name)
    }

    fn gates(&self, name: &str) -> bool {
        ENTERPRISE_WORKSPACE_TOOLS.contains(&name)
            || self
                .action_for_tool(name)
                .is_some_and(|action| action.service() == Service::Marketplace)
    }

    fn action_for_tool(&self, name: &str) -> Option<Action> {
        match name {
            "follow_schema_fork" => Some(Action::UpdateSchemaFork),
            _ => action_for_tool(name),
        }
    }

    fn allows(&self, ctx: &loco_rs::app::AppContext, name: &str) -> bool {
        !self.gates(name) || crate::edition::ee::controllers::middleware::edition::is_active(ctx)
    }
}

pub(crate) fn tool_policy() -> Arc<dyn McpToolPolicy> {
    Arc::new(ManagementToolPolicy)
}
