use crate::controllers::mcp::{YorishiroMcpServer, render, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};

use crate::edition::ee::dtos::worker_class::SetWorkerClassRequest;
use crate::edition::ee::models::workspace_worker_classes;
use crate::error::OptionExt;

#[tool_router(vis = "pub(crate)", router = tool_router_worker_class)]
impl YorishiroMcpServer {
    #[tool(
        description = "Read the workspace's worker-class assignment; without one it uses shared compute and this returns not found."
    )]
    pub(crate) async fn get_workspace_worker_class(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_worker_classes::describe_as(&self.app_context().db, &actor)
                .await
                .and_then(|record| {
                    record.or_not_found("no worker class assignment configured for this workspace")
                }),
        )
    }

    #[tool(
        description = "Assign the workspace's worker class; the deployment must declare the destination target, and a worker may still be offline."
    )]
    pub(crate) async fn update_workspace_worker_class(
        &self,
        Parameters(input): Parameters<SetWorkerClassRequest>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_worker_classes::set_as(self.app_context(), &actor, input.worker_class)
                .await
                .map(|()| serde_json::json!({"saved":true})),
        )
    }

    #[tool(
        description = "Remove the assignment, so the workspace uses shared compute; queued jobs keep their routing."
    )]
    pub(crate) async fn delete_workspace_worker_class(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let actor = verified!(self, parts);
        render(
            workspace_worker_classes::clear_as(&self.app_context().db, &actor)
                .await
                .map(|()| serde_json::json!({"reset":true})),
        )
    }
}
