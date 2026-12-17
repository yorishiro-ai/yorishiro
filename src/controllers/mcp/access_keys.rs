//! MCP tools for creating, listing, updating and deleting access keys.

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

use super::YorishiroMcpServer;
use crate::controllers::access_keys::record;
use crate::controllers::access_keys::render_created;
use crate::dtos::access_keys::{
    CreateAccessKeyRequest, ListAccessKeysResponse, UpdateAccessKeyRequest,
};
use crate::models::access_keys::IdentityAccessKeys;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteAccessKeyArgs {
    pub access_key_id: Uuid,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateAccessKeyArgs {
    pub access_key_id: Uuid,
    /// Case-sensitive tag changes; omission keeps a key and null removes it.
    #[serde(default)]
    pub resource_tags: std::collections::BTreeMap<String, Option<String>>,
    /// `false` disables the key so it no longer authenticates; `true` enables it again.
    pub enabled: Option<bool>,
    #[serde(default)]
    #[schemars(skip)]
    pub name: Option<String>,
}

#[tool_router(vis = "pub(crate)", router = tool_router_access_keys)]
impl YorishiroMcpServer {
    #[tool(
        description = "Issue a long-term key for the calling IAM user, at most two per user; the tenant root cannot issue one, and an MCP OAuth session must use a password or access-key sign-in instead. The secret is returned once. `lifetime` is a number of days (1 to 36600) or `unlimited`, the default. A key issued with a long-term key cannot outlast it; one issued from a login session can."
    )]
    pub(crate) async fn create_access_key(
        &self,
        Parameters(mut args): Parameters<CreateAccessKeyRequest>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        let resource_tags = args.take_resource_tags();
        let created = IdentityAccessKeys::create_delegated_access_key(
            &self.app_context().db,
            &auth,
            resource_tags,
            args.lifetime,
        )
        .await;
        render(created.map(|created| render_created(self.app_context(), created)))
    }

    #[tool(description = "List access keys, including revoked and expired ones, without secrets.")]
    pub(crate) async fn list_access_keys(
        &self,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        let ctx = self.app_context();
        let result = async {
            let records = IdentityAccessKeys::list_with_grants_as(&ctx.db, &auth)
                .await?
                .into_iter()
                .map(|(key, grant)| record(ctx, key, grant))
                .collect();
            Ok::<_, crate::error::YorishiroError>(ListAccessKeysResponse { keys: records })
        }
        .await;
        render(result)
    }

    #[tool(
        description = "Change a key's tags or enabled flag; a disabled key no longer authenticates. A key's lifetime is fixed when it is issued."
    )]
    pub(crate) async fn update_access_key(
        &self,
        Parameters(args): Parameters<UpdateAccessKeyArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        let ctx = self.app_context();
        let change = UpdateAccessKeyRequest {
            resource_tags: args.resource_tags,
            enabled: args.enabled,
            name: args.name,
        }
        .into_change();
        let result = IdentityAccessKeys::update_as(&ctx.db, &auth, args.access_key_id, change)
            .await
            .map(|(key, grant)| record(ctx, key, grant));
        render(result)
    }

    #[tool(
        description = "Delete an access key so it can no longer authenticate; its history is kept without the secret."
    )]
    pub(crate) async fn delete_access_key(
        &self,
        Parameters(args): Parameters<DeleteAccessKeyArgs>,
        Extension(parts): Extension<Parts>,
    ) -> Result<CallToolResult, ErrorData> {
        let auth = verified!(self, parts);
        render(
            IdentityAccessKeys::delete_as(&self.app_context().db, &auth, args.access_key_id)
                .await
                .map(|()| serde_json::json!({"deleted":true})),
        )
    }
}
