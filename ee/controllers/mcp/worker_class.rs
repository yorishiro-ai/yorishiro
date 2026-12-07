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
        description = "Read the selected workspace's explicit worker-class assignment (requires the workspace:GetWorkspaceWorkerClass action); missing assignments use shared compute and return not found here"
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
        description = "Assign the selected workspace's worker class (requires the workspace:UpdateWorkspaceWorkerClass action); the deployment must declare the destination worker target, which does not guarantee a worker is online"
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
        description = "Remove the selected workspace's worker-class assignment and fall back to shared compute (requires the workspace:DeleteWorkspaceWorkerClass action); queued jobs retain their existing routing"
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
