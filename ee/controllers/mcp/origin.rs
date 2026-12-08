//! MCP tools for schema upstream-change detection and merge.
//!
//! Exposes the three origin operations: list pending upstream changes, preview a merge,
//! and apply the merge, so MCP clients can discover and act on template updates.

use crate::controllers::mcp::{YorishiroMcpServer, ok_json, render, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::tool;
use rmcp::tool_router;
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize, JsonSchema)]
pub(crate) struct ListUpstreamChangesArgs {
    /// Maximum number of results (defaults to 25 if omitted).
    pub(crate) limit: Option<i64>,
    /// Number of records to skip (defaults to 0 if omitted).
    pub(crate) offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MergePreviewArgs {
    /// ID of the schema to preview a merge for.
    pub(crate) schema_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
pub(crate) struct MergeApplyArgs {
    /// ID of the schema to merge.
    pub(crate) schema_id: Uuid,
}

#[tool_router(vis = "pub(crate)", router = tool_router_origin)]
impl YorishiroMcpServer {
    #[tool(
        description = "List schemas in the selected workspace with pending updates from their origin templates."
    )]
    pub(crate) async fn list_schema_upstream_changes(
        &self,
        Parameters(args): Parameters<ListUpstreamChangesArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let page = crate::models::pagination::ListParams::from(&args);
        let changes = try_tool!(
            crate::edition::ee::models::schema_schemas::list_for_actor(
                self.app_context(),
                &actor,
                page,
            )
            .await
        );
        ok_json(changes)
    }

    #[tool(
        description = "Preview changes and conflicts without writing a schema version. The workspace schema must originate from a template library item."
    )]
    pub(crate) async fn preview_schema_merge(
        &self,
        Parameters(args): Parameters<MergePreviewArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            crate::edition::ee::models::schema_schemas::merge_preview_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
            )
            .await,
        )
    }

    #[tool(
        description = "Merge changes from the originating template library item into a new schema version. Reports breaking changes and refuses conflicts. A schema that did not come from a library template cannot be merged."
    )]
    pub(crate) async fn apply_schema_merge(
        &self,
        Parameters(args): Parameters<MergeApplyArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            crate::edition::ee::models::schema_schemas::merge_apply_for_actor(
                self.app_context(),
                actor,
                args.schema_id,
            )
            .await,
        )
    }
}

crate::dtos::common::list_params_from!(ListUpstreamChangesArgs);
