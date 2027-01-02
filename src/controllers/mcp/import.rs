//! The one import tool the REST bridge cannot serve: its body is raw JSON Lines, not a JSON object.
//! `get_import_job` is served from `/api/import-jobs/{import_job_id}` like any other REST operation.

use crate::controllers::mcp::{ok_json, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool;
use rmcp::tool_router;
use schemars::JsonSchema;
use serde::Deserialize;

use super::YorishiroMcpServer;
use crate::dtos::jobs::ImportJobAccepted;

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ImportJsonlArgs {
    /// One `{"kind":"schema"|"entity"|"relation","record":{...}}` object per line, as returned by `export_workspace`.
    pub jsonl: String,
}

#[tool_router(vis = "pub(crate)", router = tool_router_import)]
impl YorishiroMcpServer {
    #[tool(
        description = "Import a JSON Lines document in the export format, all or nothing. Records get new IDs, so importing twice duplicates them, and an imported active schema replaces the active one. Poll get_import_job. If the document is too large for a tool call, send it as raw JSONL to POST /api/import-jobs. Authorization is per job: a Deny on individual entities or schemas does not apply."
    )]
    pub async fn create_import_job(
        &self,
        Parameters(args): Parameters<ImportJsonlArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let import_job_id = try_tool!(
            crate::workers::import::enqueue_for_actor(self.app_context(), actor, args.jsonl).await
        );
        ok_json(ImportJobAccepted { import_job_id })
    }
}
