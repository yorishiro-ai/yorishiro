//! The enterprise MCP tool set and the policy that classifies and gates its tools.
//! Each submodule defines the tools of one enterprise feature, and `tool_router` composes them for the overlay.

mod embedding;
mod entity_columns;
mod marketplace;
mod origin;
mod schema_forks;
mod worker_class;

use std::sync::Arc;

use rmcp::handler::server::router::tool::ToolRouter;

use crate::controllers::mcp::McpToolPolicy;
use crate::controllers::mcp::YorishiroMcpServer;
use crate::controllers::mcp::compose_tool_routers;
use crate::controllers::mcp::policy::action_for_tool;
use crate::models::iam::policy::Service;

struct ManagementToolPolicy;

/// Enterprise tools that select a workspace like the community ones do.
const ENTERPRISE_WORKSPACE_SELECTION_TOOLS: &[&str] = &[
    "apply_schema_merge",
    "create_schema_fork",
    "delete_schema_fork",
    "delete_workspace_embedding_provider",
    "delete_workspace_entity_columns",
    "delete_workspace_worker_class",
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
            || ENTERPRISE_WORKSPACE_SELECTION_TOOLS.contains(&name)
    }

    fn allows(&self, ctx: &loco_rs::app::AppContext, name: &str) -> bool {
        let gated =
            action_for_tool(name).is_some_and(|action| action.service() == Service::Marketplace);
        !gated || crate::edition::ee::controllers::middleware::edition::is_active(ctx)
    }
}

/// The complete enterprise-only MCP tool set.
#[must_use]
pub fn tool_router() -> ToolRouter<YorishiroMcpServer> {
    compose_tool_routers([
        YorishiroMcpServer::tool_router_origin(),
        YorishiroMcpServer::tool_router_entity_columns(),
        YorishiroMcpServer::tool_router_worker_class(),
        YorishiroMcpServer::tool_router_embedding(),
        YorishiroMcpServer::tool_router_schema_forks(),
        YorishiroMcpServer::tool_router_marketplace(),
    ])
}

pub(crate) fn tool_policy() -> Arc<dyn McpToolPolicy> {
    Arc::new(ManagementToolPolicy)
}
