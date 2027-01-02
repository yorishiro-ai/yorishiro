//! The community MCP server: tool router composition, result conversion and the `/mcp` transport mount.
//!
//! The submodules define the tools of each feature, and the REST bridge turns selected REST operations into more.

pub(crate) mod authorize;
mod export;
mod import;
mod oauth;
pub(crate) mod policy;
mod prompts;
mod rest;
mod server;

use std::collections::HashSet;
use std::sync::Arc;

use axum::Router;
use axum::http::request::Parts;
use loco_rs::app::AppContext;
use loco_rs::controller::middleware::secure_headers::SecureHeaders;
use rmcp::ErrorData;
use rmcp::RoleServer;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ResultType, ServerCapabilities, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{ServerHandler, tool_handler};

use crate::controllers::middleware::auth;
use crate::error::YorishiroError;
use crate::models::access_keys::AuthContext;
pub(crate) use oauth::McpRestRequest;

pub(crate) use authorize::VerifyOutcome;
pub use policy::{McpToolPolicy, McpToolSet, tool_name_for_operation};
pub(crate) use rest::document_tool;
pub use server::YorishiroMcpServer;

#[must_use]
pub fn community_tool_router() -> ToolRouter<YorishiroMcpServer> {
    compose_tool_routers([
        YorishiroMcpServer::tool_router_export(),
        YorishiroMcpServer::tool_router_import(),
    ])
}

/// # Panics
/// Panics if an internal invariant required by this operation is violated.
pub fn compose_tool_routers(
    routers: impl IntoIterator<Item = ToolRouter<YorishiroMcpServer>>,
) -> ToolRouter<YorishiroMcpServer> {
    let mut composed = ToolRouter::new();
    let mut names = HashSet::new();
    for router in routers {
        for name in router.map.keys() {
            assert!(
                names.insert(name.to_string()),
                "duplicate MCP tool name: {name}"
            );
        }
        composed += router;
    }
    composed
}

/// Converts a business-logic error into a tool call result (`is_error: true`).
/// `Internal` errors are logged with detail but only a generic message reaches the client, matching the REST adapter's `ApiError` policy.
pub(crate) fn err_to_tool_result(err: YorishiroError) -> CallToolResult {
    crate::controllers::middleware::access_log::failed(&err);
    let (status, body) = err.into_http_parts();
    if crate::controllers::middleware::access_log::is_denial(status) {
        crate::controllers::middleware::access_log::denied();
    }
    error_body_to_tool_result(body)
}

fn error_body_to_tool_result(body: serde_json::Value) -> CallToolResult {
    let mut message = body["error"]["message"]
        .as_str()
        .unwrap_or("request failed")
        .to_owned();
    if let Some(details) = body["error"]["details"].as_array() {
        for detail in details {
            if let (Some(field), Some(problem)) =
                (detail["field"].as_str(), detail["problem"].as_str())
            {
                message.push_str("\n  ");
                message.push_str(field);
                message.push_str(": ");
                message.push_str(problem);
            }
        }
    }
    if let Some(hint) = body["error"]["hint"]
        .as_str()
        .filter(|hint| !hint.is_empty())
    {
        message.push_str("\nhint: ");
        message.push_str(hint);
    }
    let mut result = CallToolResult::error(vec![ContentBlock::text(message)]);
    result.structured_content = Some(body);
    result
}

macro_rules! verified {
    ($server:expr, $parts:expr) => {
        match $server.verify(&$parts).await? {
            $crate::controllers::mcp::VerifyOutcome::Verified(actor) => actor,
            $crate::controllers::mcp::VerifyOutcome::Denied(denied) => return Ok(denied),
        }
    };
}

macro_rules! try_tool {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return Ok($crate::controllers::mcp::err_to_tool_result(error)),
        }
    };
}

pub(crate) use {try_tool, verified};

/// An object result also travels as `structuredContent`, so a client reads fields without parsing text.
/// Any other value (a list, a scalar) stays a text block, as MCP requires `structuredContent` to be an object.
pub(crate) fn ok_json(value: impl serde::Serialize) -> Result<CallToolResult, ErrorData> {
    let value = serde_json::to_value(&value).map_err(crate::error::mcp_internal)?;
    if value.is_object() {
        return Ok(CallToolResult::structured(value));
    }
    let text = serde_json::to_string(&value).map_err(crate::error::mcp_internal)?;
    Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
}

/// Mounts the MCP service on the router.
///
/// `rmcp`'s `StreamableHttpService` is a plain `tower::Service`, so it cannot use `Hooks::routes()` and is nested in `Hooks::after_routes` instead.
///
/// # Panics
/// Panics if application settings cannot be decoded.
pub fn mount<F>(router: Router, ctx: &AppContext, server_factory: F) -> Router
where
    F: Fn(AppContext) -> YorishiroMcpServer + Clone + Send + Sync + 'static,
{
    // Loco's middleware is already applied to `router`, so what is mounted here needs the headers of its own.
    let secure_headers = ctx
        .config
        .server
        .middlewares
        .secure_headers
        .as_ref()
        .filter(|headers| headers.enable)
        .map(|headers| SecureHeaders::new(headers).expect("invalid secure headers configuration"));
    let ctx = ctx.clone();
    let transport_config = transport_config(&ctx.config).expect("invalid MCP configuration");
    let settings = ctx
        .config
        .settings::<crate::data::settings::Settings>()
        .expect("invalid MCP configuration");
    let oauth = settings.mcp.oauth.map(|settings| {
        Arc::new(
            oauth::OAuth::new(ctx.clone(), &settings).expect("invalid MCP OAuth configuration"),
        )
    });
    let gate = axum::middleware::from_fn_with_state(
        (ctx.clone(), oauth.clone()),
        authorize::require_credential,
    );
    let mut sessions = LocalSessionManager::default();
    sessions.session_config.keep_alive = seconds(settings.mcp.session_idle_seconds);
    let mcp_service = StreamableHttpService::new(
        move || Ok(server_factory(ctx.clone())),
        sessions.into(),
        transport_config,
    );

    let transport = Router::new().fallback_service(mcp_service).layer(gate);
    let mut mounted = Router::new().nest("/mcp", transport);
    if let Some(oauth) = oauth {
        mounted = oauth::OAuth::mount(oauth, mounted);
    }
    if let Some(secure_headers) = secure_headers {
        mounted = mounted.layer(secure_headers);
    }
    router.merge(mounted)
}

/// Derives MCP HTTP security settings from the server's shared network configuration.
///
/// # Errors
/// Returns an error if application settings cannot be decoded.
pub fn transport_config(
    config: &loco_rs::config::Config,
) -> loco_rs::Result<StreamableHttpServerConfig> {
    let settings = config.settings::<crate::data::settings::Settings>()?;
    let mut transport = StreamableHttpServerConfig::default().enforce_origin_validation();
    transport.sse_keep_alive = seconds(settings.mcp.sse_keep_alive_seconds);
    let hosts: Vec<String> = settings
        .mcp
        .allowed_hosts
        .iter()
        .filter(|host| !host.trim().is_empty())
        .cloned()
        .collect();
    if hosts.is_empty() {
        // No list means any Host is accepted; the network or a reverse proxy is the boundary then.
        transport = transport.disable_allowed_hosts();
    } else {
        // A configured list is the whole policy, not an addition to the defaults.
        transport.allowed_hosts = hosts;
    }
    if let Some(cors) = config
        .server
        .middlewares
        .cors
        .as_ref()
        .filter(|cors| cors.enable)
    {
        // rmcp treats portless entries as any port, unlike browser CORS's exact origins.
        for origin in &cors.allow_origins {
            let uri = origin.parse::<axum::http::Uri>().map_err(|error| {
                loco_rs::Error::Message(format!("invalid allowed origin: {error}"))
            })?;
            let port = match uri.scheme_str() {
                Some("https") => 443,
                _ => 80,
            };
            transport.allowed_origins.push(if uri.port_u16().is_none() {
                format!("{origin}:{port}")
            } else {
                origin.clone()
            });
        }
    }
    Ok(transport)
}

/// Zero turns the timer off.
fn seconds(value: u64) -> Option<std::time::Duration> {
    (value > 0).then(|| std::time::Duration::from_secs(value))
}
