//! The REST export answers newline-delimited JSON, which the bridge cannot read as one JSON value.

use crate::controllers::mcp::{try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::model::CallToolResult;
use rmcp::model::ContentBlock;
use rmcp::{tool, tool_router};

use super::YorishiroMcpServer;
use crate::models::transfer::export;

#[tool_router(vis = "pub(crate)", router = tool_router_export)]
impl YorishiroMcpServer {
    #[tool(
        description = "Export the workspace's schemas, entities and relations as JSON Lines. Entity version history is not included. Fails above 10,000 records or 8 MiB. Authorization is per job: a Deny on individual entities or schemas does not apply."
    )]
    pub(crate) async fn export_workspace(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let lines = try_tool!(export::export_jsonl_for_actor(self.app_context(), actor).await);
        Ok(CallToolResult::success(vec![ContentBlock::text(lines)]))
    }
}
