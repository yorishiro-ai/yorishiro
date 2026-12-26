//! The MCP server type and its tool dispatch.

use crate::controllers::middleware::access_log;

use super::{
    AppContext, Arc, CallToolRequestParams, CallToolResponse, ErrorData, ListToolsResult,
    McpToolPolicy, PaginatedRequestParams, RequestContext, ResultType, RoleServer,
    ServerCapabilities, ServerConfig, ServerHandler, ToolRouter, err_to_tool_result, tool_handler,
};

const TOOL_PAGE_SIZE: usize = 32;

#[derive(Clone)]
pub struct YorishiroMcpServer {
    ctx: AppContext,
    tool_router: ToolRouter<Self>,
    tool_policy: Arc<dyn McpToolPolicy>,
}

impl YorishiroMcpServer {
    fn accepts_workspace_selection(&self, tool: &rmcp::model::Tool) -> bool {
        self.tool_policy.accepts_workspace_selection(&tool.name)
            && tool
                .input_schema
                .get("properties")
                .is_none_or(|properties| properties.get("workspace_id").is_none())
    }

    fn advertised_tool(&self, mut tool: rmcp::model::Tool) -> rmcp::model::Tool {
        tool.annotations = Some(super::policy::tool_annotations(
            &tool.name,
            self.tool_policy.read_only(&tool.name),
            self.tool_policy.action_for_tool(&tool.name),
        ));
        if !self.accepts_workspace_selection(&tool) {
            return tool;
        }
        let schema = Arc::make_mut(&mut tool.input_schema);
        let properties = schema
            .entry("properties")
            .or_insert_with(|| serde_json::json!({}));
        if let Some(properties) = properties.as_object_mut() {
            properties
                .entry("workspace_id")
                .or_insert_with(|| serde_json::json!({"type":"string", "format":"uuid"}));
        }
        tool
    }

    pub(crate) fn new(
        ctx: AppContext,
        tool_router: ToolRouter<Self>,
        tool_policy: Arc<dyn McpToolPolicy>,
    ) -> Self {
        Self {
            ctx,
            tool_router,
            tool_policy,
        }
    }

    pub(crate) const fn app_context(&self) -> &AppContext {
        &self.ctx
    }

    pub(crate) async fn verify(
        &self,
        parts: &axum::http::request::Parts,
    ) -> Result<super::VerifyOutcome, ErrorData> {
        super::authorize::verify(self.app_context(), parts).await
    }

    async fn dispatch_tool(
        &self,
        mut request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if !self.tool_policy.allows(&self.ctx, request.name.as_ref()) {
            return Err(ErrorData::invalid_params("tool not found", None));
        }
        if self
            .tool_router
            .get(&request.name)
            .is_some_and(|tool| self.accepts_workspace_selection(tool))
            && let Some(workspace) = request
                .arguments
                .as_mut()
                .and_then(|args| args.remove("workspace_id"))
        {
            let workspace = workspace
                .as_str()
                .and_then(|value| uuid::Uuid::parse_str(value).ok())
                .ok_or_else(|| ErrorData::invalid_params("workspace_id must be a UUID", None))?;
            if let Some(parts) = context.extensions.get_mut::<axum::http::request::Parts>() {
                let value = axum::http::HeaderValue::from_str(&workspace.to_string())
                    .map_err(crate::error::mcp_internal)?;
                if parts
                    .headers
                    .get_all(crate::models::access_keys::WORKSPACE_HEADER)
                    .iter()
                    .any(|header| {
                        header
                            .to_str()
                            .ok()
                            .and_then(|header| uuid::Uuid::parse_str(header.trim()).ok())
                            != Some(workspace)
                    })
                {
                    return Err(ErrorData::invalid_params(
                        "workspace_id conflicts with x-workspace-id",
                        None,
                    ));
                }
                parts
                    .headers
                    .insert(crate::models::access_keys::WORKSPACE_HEADER, value);
            }
        }
        let maintenance = match crate::models::system_maintenance::get(&self.ctx.db).await {
            Ok(state) => state,
            Err(error) => return Ok(err_to_tool_result(error).into()),
        };
        if let Some(error) = maintenance.refusal(!self.tool_policy.read_only(request.name.as_ref()))
        {
            return Ok(err_to_tool_result(error).into());
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }
}

impl YorishiroMcpServer {
    fn tool_listing(
        &self,
        cursor: Option<&str>,
        context: &RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        // rmcp lists tools sorted by name, which the cursor's partition point relies on.
        let mut tools = self.tool_router.list_all();
        tools.retain(|tool| self.tool_policy.allows(&self.ctx, tool.name.as_ref()));
        let start = match cursor {
            Some(cursor) => {
                let name = cursor.strip_prefix("tools:").unwrap_or_default();
                if self.tool_router.get(name).is_none() {
                    return Err(ErrorData::invalid_params("invalid tools cursor", None));
                }
                // The policy can stop listing a tool between pages, so resume after its name, listed or not.
                tools.partition_point(|tool| tool.name.as_ref() <= name)
            }
            None => 0,
        };
        let end = (start + TOOL_PAGE_SIZE).min(tools.len());
        let next_cursor = (end < tools.len()).then(|| format!("tools:{}", tools[end - 1].name));
        let tools = tools
            .drain(start..end)
            .map(|tool| self.advertised_tool(tool))
            .collect();
        Ok(ListToolsResult {
            result_type: Some(ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Public),
        })
    }

    async fn track_discovery<T>(
        &self,
        context: &RequestContext<RoleServer>,
        operation: &str,
        result: Result<T, ErrorData>,
    ) -> Result<T, ErrorData> {
        use crate::models::api_events::{TrailOutcome, TrailTransport};

        let (request_id, source_ip, user_agent) = request_source(context);
        let call = access_log::Call {
            transport: TrailTransport::Mcp,
            operation,
            request_id: request_id.as_deref(),
            read_only: true,
            trace: access_log::completion_log_enabled(&self.ctx),
            source_ip,
            user_agent: &user_agent,
            parameters: serde_json::json!({}),
        };
        access_log::track(
            call,
            &self.ctx.db,
            async {
                if let Some(parts) = context.extensions.get::<axum::http::request::Parts>() {
                    super::authorize::attribute_public_request(&self.ctx, parts).await;
                }
                result
            },
            |result| match result {
                Ok(_) => (TrailOutcome::Success, None),
                Err(error) => (TrailOutcome::Failed, Some(i64::from(error.code.0))),
            },
            || {
                Err(crate::error::mcp_internal(
                    "the call could not be recorded in the audit trail",
                ))
            },
        )
        .await
    }
}

#[tool_handler(router = self.tool_router.clone())]
impl ServerHandler for YorishiroMcpServer {
    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::InitializeResult, ErrorData> {
        context.peer.set_peer_info(request.clone());
        self.track_discovery(&context, "initialize", self.negotiate_initialize(&request))
            .await
    }

    async fn ping(&self, context: RequestContext<RoleServer>) -> Result<(), ErrorData> {
        self.track_discovery(&context, "ping", Ok(())).await
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::DiscoverResult, ErrorData> {
        let result = rmcp::model::DiscoverResult::from_server_info(
            self.supported_protocol_versions().into_owned(),
            self.get_info(),
        );
        self.track_discovery(&context, "server/discover", Ok(result))
            .await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let (request_id, source_ip, user_agent) = request_source(&context);
        let tool = self
            .tool_router
            .get(&request.name)
            .map_or_else(|| "<unknown tool>".to_owned(), |tool| tool.name.to_string());
        let parameters = request.arguments.as_ref().map_or_else(
            || serde_json::json!({}),
            |arguments| {
                crate::models::api_events::identifiers(
                    arguments.iter().map(|(key, value)| (key.as_str(), value)),
                )
            },
        );
        let call = access_log::Call {
            transport: crate::models::api_events::TrailTransport::Mcp,
            operation: &tool,
            request_id: request_id.as_deref(),
            read_only: self.tool_policy.read_only(&tool),
            trace: access_log::completion_log_enabled(&self.ctx),
            source_ip,
            user_agent: &user_agent,
            parameters,
        };
        access_log::track(
            call,
            &self.ctx.db,
            self.dispatch_tool(request, context),
            |result| match result {
                Err(error) => (
                    crate::models::api_events::TrailOutcome::Failed,
                    Some(i64::from(error.code.0)),
                ),
                Ok(CallToolResponse::Complete(response)) if response.is_error == Some(true) => {
                    (crate::models::api_events::TrailOutcome::Failed, None)
                }
                Ok(_) => (crate::models::api_events::TrailOutcome::Success, None),
            },
            || {
                Err(crate::error::mcp_internal(
                    "the call could not be recorded in the audit trail",
                ))
            },
        )
        .await
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cursor = request.as_ref().and_then(|params| params.cursor.as_deref());
        self.track_discovery(&context, "tools/list", self.tool_listing(cursor, &context))
            .await
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        if !self.tool_policy.allows(&self.ctx, name) {
            return None;
        }
        self.tool_router
            .get(name)
            .cloned()
            .map(|tool| self.advertised_tool(tool))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListPromptsResult, ErrorData> {
        self.track_discovery(&context, "prompts/list", Ok(super::prompts::list()))
            .await
    }

    async fn get_prompt(
        &self,
        request: rmcp::model::GetPromptRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, ErrorData> {
        self.track_discovery(
            &context,
            "prompts/get",
            super::prompts::get(&request).map(Into::into),
        )
        .await
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .build(),
        )
            .with_server_info(server_info())
            .with_instructions(
            "Yorishiro is a multi-tenant knowledge store with user-defined schemas. \
             Every tool call requires authentication via the `Authorization` header: `Bearer <key>` for a temporary (`YSIA...`) or legacy (`ysr_...`) key, \
             and HTTP Basic with the key ID as username and the secret as password for a long-term (`YKIA...`) key. \
             For interactive access, `yorishiro login https://<server>` obtains a 15-minute Bearer token through browser sign-in. \
             IAM policies decide which operations a key's user or IAM role may perform. \
             Select a workspace with the `workspace_id` tool argument or `x-workspace-id` header. \
             Without selection, a tenant with one workspace acts on it, lists span permitted workspaces, while search needs one selected workspace, resource IDs resolve their workspace, \
             and destination operations select a workspace only when exactly one is permitted. \
             Keys of the tenant root user have full tenant access; prefer keys of users limited by IAM policies, which keep the grants of their user.",
        )
    }
}

/// What a client sees as this server, from the package's own metadata.
/// rmcp's default would report rmcp itself, since it is read when rmcp is built.
fn server_info() -> rmcp::model::Implementation {
    let mut info = rmcp::model::Implementation::new("yorishiro", env!("CARGO_PKG_VERSION"));
    info.title = Some("Yorishiro".into());
    info.description = Some(env!("CARGO_PKG_DESCRIPTION").into());
    info
}

fn request_source(
    context: &RequestContext<RoleServer>,
) -> (Option<String>, Option<std::net::IpAddr>, String) {
    let parts = context.extensions.get::<axum::http::request::Parts>();
    (
        parts
            .and_then(|parts| access_log::request_id(&parts.extensions))
            .map(str::to_owned),
        parts.and_then(|parts| access_log::source_ip(&parts.extensions)),
        parts.map_or_default(|parts| access_log::user_agent(&parts.headers).to_owned()),
    )
}
