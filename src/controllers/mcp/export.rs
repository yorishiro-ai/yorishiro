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
        description = "Export schemas, entities, and relations as newline-delimited JSON. If the document does not fit in an encoded create_import_job request, send it raw to POST /api/import-jobs."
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
