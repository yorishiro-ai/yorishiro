//! MCP tools for reading and changing which columns the Entities table shows per workspace and entity type.

use crate::controllers::mcp::{YorishiroMcpServer, ok_json, render, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::edition::ee::models::entity_column_preferences;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListColumnsArgs {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetColumnsArgs {
    pub entity_type: String,
    pub columns: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResetColumnsArgs {
    pub entity_type: String,
}

#[tool_router(vis = "pub(crate)", router = tool_router_entity_columns)]
impl YorishiroMcpServer {
    #[tool(
        description = "List the workspace's entity-table column preferences, shared by its users."
    )]
    pub(crate) async fn list_workspace_entity_columns(
        &self,
        Parameters(args): Parameters<ListColumnsArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            entity_column_preferences::list_for_actor(
                self.app_context(),
                &actor,
                crate::models::pagination::ListParams::from(&args),
            )
            .await,
        )
    }

    #[tool(
        description = "Replace the visible columns for one entity type; schema definitions are unchanged."
    )]
    pub(crate) async fn update_workspace_entity_columns(
        &self,
        Parameters(args): Parameters<SetColumnsArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            entity_column_preferences::set_for_actor(
                self.app_context(),
                actor,
                &args.entity_type,
                &args.columns,
            )
            .await,
        )
    }

    #[tool(
        description = "Reset the columns for one entity type to the schema defaults; only the display preference is removed."
    )]
    pub(crate) async fn delete_workspace_entity_columns(
        &self,
        Parameters(args): Parameters<ResetColumnsArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        try_tool!(
            entity_column_preferences::clear_for_actor(
                self.app_context(),
                actor,
                &args.entity_type
            )
            .await
        );
        ok_json(serde_json::json!({"reset": true}))
    }
}

crate::dtos::common::list_params_from!(ListColumnsArgs);
