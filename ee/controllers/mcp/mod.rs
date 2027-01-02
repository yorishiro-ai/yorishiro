//! The enterprise MCP policy: its tools need a licence.

use std::sync::Arc;

use crate::controllers::mcp::McpToolPolicy;
use crate::controllers::mcp::policy::action_for_tool;
use crate::models::iam::policy::Action;

struct ManagementToolPolicy;

impl McpToolPolicy for ManagementToolPolicy {
    fn serves_gated(&self, ctx: &loco_rs::app::AppContext) -> bool {
        crate::edition::ee::controllers::middleware::edition::is_active(ctx)
    }

    fn action_for_tool(&self, name: &str) -> Option<Action> {
        match name {
            "follow_schema_fork" => Some(Action::UpdateSchemaFork),
            _ => action_for_tool(name),
        }
    }
}

pub(crate) fn tool_policy() -> Arc<dyn McpToolPolicy> {
    Arc::new(ManagementToolPolicy)
}
