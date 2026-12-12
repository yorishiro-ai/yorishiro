//! MCP tools for workspace schema forks: listing, creating, updating and deleting a fork of an upstream schema.

use crate::controllers::mcp::{YorishiroMcpServer, ok_json, render, try_tool, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use crate::edition::ee::models::workspace_schema_forks as model;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForkIdArgs {
    pub fork_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateForkArgs {
    pub fork_id: Uuid,
    pub definition: Option<serde_json::Value>,
    pub action: Option<String>,
    #[serde(default)]
    pub force: bool,
    pub expected_fork_schema_version: Option<i32>,
    pub expected_source_schema_version: Option<i32>,
}

#[tool_router(vis = "pub(crate)", router = tool_router_schema_forks)]
impl YorishiroMcpServer {
    #[tool(description = "List schema forks, optionally for one workspace.")]
    pub(crate) async fn list_schema_forks(
        &self,
        Parameters(page): Parameters<crate::dtos::iam::ListIam>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            model::list_for_actor(
                self.app_context(),
                &actor,
                crate::models::pagination::ListParams::from(&page),
            )
            .await,
        )
    }

    #[tool(description = "Read a schema fork, including its current head.")]
    pub(crate) async fn get_schema_fork(
        &self,
        Parameters(args): Parameters<ForkIdArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(model::get_for_actor(self.app_context(), actor, args.fork_id).await)
    }

    #[tool(
        description = "Create a fork of a source schema in the same tenant; the source is not modified."
    )]
    pub(crate) async fn create_schema_fork(
        &self,
        Parameters(input): Parameters<model::CreateInput>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(model::create_for_actor(self.app_context(), actor, input).await)
    }

    #[tool(
        description = "Edit a schema fork by supplying a complete definition, or explicitly follow its upstream source with action=follow. Following refuses to discard local edits unless force is true."
    )]
    pub(crate) async fn update_schema_fork(
        &self,
        Parameters(args): Parameters<UpdateForkArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        let definition = args
            .definition
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| ErrorData::invalid_params(error.to_string(), None))?;
        let input = model::UpdateInput {
            definition,
            action: args.action,
            force: args.force,
            expected_fork_schema_version: args.expected_fork_schema_version,
            expected_source_schema_version: args.expected_source_schema_version,
        };
        render(model::update_for_actor(self.app_context(), actor, args.fork_id, input).await)
    }

    #[tool(description = "Delete a fork association; the source schema is kept.")]
    pub(crate) async fn delete_schema_fork(
        &self,
        Parameters(args): Parameters<ForkIdArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        try_tool!(model::delete_for_actor(self.app_context(), actor, args.fork_id).await);
        ok_json(serde_json::json!({"deleted":true}))
    }
}
