use crate::controllers::mcp::{YorishiroMcpServer, render, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};

use crate::edition::ee::dtos::inference::SetLlmKeyRequest;
use crate::edition::ee::models::workspace_llm_keys;
use crate::error::OptionExt;

#[tool_router(vis = "pub(crate)", router = tool_router_llm)]
impl YorishiroMcpServer {
    #[tool(
        description = "Read the workspace's inference endpoint and model without its secret. Returns not found when no provider is configured."
    )]
    pub(crate) async fn get_workspace_llm_provider(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_llm_keys::describe_as(&self.app_context().db, &actor)
                .await
                .and_then(|record| record.or_not_found("no LLM credentials configured")),
        )
    }

    #[tool(
        description = "Set the workspace's inference endpoint, model and secret after checking them with a sample chat completion. The response omits the secret."
    )]
    pub(crate) async fn update_workspace_llm_provider(
        &self,
        Parameters(input): Parameters<SetLlmKeyRequest>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_llm_keys::set_as(
                self.app_context(),
                &actor,
                &input.base_url,
                &input.model,
                &input.api_key,
            )
            .await
            .map(|()| serde_json::json!({"saved":true})),
        )
    }

    #[tool(
        description = "Remove the workspace's inference provider settings. Calls already in progress continue."
    )]
    pub(crate) async fn delete_workspace_llm_provider(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_llm_keys::clear_as(&self.app_context().db, &actor)
                .await
                .map(|()| serde_json::json!({"reset":true})),
        )
    }
}
