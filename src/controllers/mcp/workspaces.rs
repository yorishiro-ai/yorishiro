//! MCP tools for workspaces.

use std::collections::BTreeMap;

use crate::controllers::mcp::{render, verified};
use axum::http::request::Parts;
use rmcp::ErrorData;
use rmcp::handler::server::common::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use uuid::Uuid;

use super::{YorishiroMcpServer, err_to_tool_result};
use crate::dtos::workspaces::CreateWorkspaceRequest;
use crate::models::{tenancy, workspace_workspaces};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceArgs {
    pub workspace_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateWorkspaceArgs {
    pub workspace_id: Uuid,
    pub name: Option<String>,
    /// Set the manual entity cap; null clears it and omission leaves it unchanged.
    #[serde(default)]
    pub max_entities: crate::dtos::common::NullableUpdate<i32>,
    /// Case-sensitive tag changes. `Name` is the display name; omission keeps a key and null removes it.
    #[serde(default)]
    pub resource_tags: BTreeMap<String, Option<String>>,
}

#[tool_router(vis = "pub(crate)", router = tool_router_workspaces)]
impl YorishiroMcpServer {
    #[tool(description = "List the workspaces the caller can read.")]
    pub(crate) async fn list_workspaces(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        let result = async {
            let mut records = Vec::new();
            for record in
                workspace_workspaces::list_for_actor(&self.app_context().db, &auth).await?
            {
                records.push(record.present(self.app_context()).await);
            }
            Ok::<_, crate::error::YorishiroError>(records)
        }
        .await;
        render(result)
    }

    #[tool(
        description = "Get workspace details, counts, effective entity cap and the embedding in use"
    )]
    pub(crate) async fn get_workspace(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        render(
            workspace_workspaces::detail_for_actor(self.app_context(), &auth, args.workspace_id)
                .await,
        )
    }

    #[tool(description = "Create a workspace.")]
    pub(crate) async fn create_workspace(
        &self,
        Parameters(args): Parameters<CreateWorkspaceRequest>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        match tenancy::create_workspace_in_context(
            self.app_context(),
            &auth,
            &args.name,
            args.max_entities,
        )
        .await
        {
            Ok(workspace) => match workspace_workspaces::WorkspaceRecord::try_from(workspace) {
                Ok(record) => render(Ok(record.present(self.app_context()).await)),
                Err(error) => Ok(err_to_tool_result(error)),
            },
            Err(error) => Ok(err_to_tool_result(error)),
        }
    }

    #[tool(
        description = "Update a workspace's name or resource tags, including its display name (Name). Changing the manual entity cap also needs permission to update the tenant."
    )]
    pub(crate) async fn update_workspace(
        &self,
        Parameters(args): Parameters<UpdateWorkspaceArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        let result = async {
            let record = workspace_workspaces::update_as(
                &self.app_context().db,
                &auth,
                args.workspace_id,
                crate::dtos::workspaces::UpdateWorkspaceRequest {
                    name: args.name,
                    max_entities: args.max_entities,
                    resource_tags: args.resource_tags,
                },
            )
            .await?;
            Ok::<_, crate::error::YorishiroError>(record.present(self.app_context()).await)
        }
        .await;
        render(result)
    }

    #[tool(
        description = "Permanently delete a workspace and its data. The tenant's last workspace cannot be deleted."
    )]
    pub(crate) async fn delete_workspace(
        &self,
        Parameters(args): Parameters<WorkspaceArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        render(
            tenancy::delete_workspace_as(&self.app_context().db, &auth, args.workspace_id)
                .await
                .map(|()| serde_json::json!({"deleted":true})),
        )
    }
}
