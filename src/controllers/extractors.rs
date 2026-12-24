//! Request extractors that authenticate a caller.
//!
//! Model operations open and authorize their own scoped transactions.

use std::sync::Arc;

use axum::extract::{FromRef, FromRequestParts};
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::middleware::auth;
use crate::error::YorishiroError;
use crate::models::access_keys;

use super::ApiError;

/// Emits a `warn` for a request rejected before it reaches a handler (bad or missing key).
/// The presented key is never logged: only the caller IP (when `ConnectInfo` is present), the path, and the reason.
fn log_auth_rejection(parts: &Parts, err: &YorishiroError) {
    let client = super::middleware::client_network::client_ip(&parts.extensions)
        .map_or_else(|| "unknown".to_string(), |address| address.to_string());
    tracing::warn!(client = %client, path = %parts.uri.path(), error = %err, "request rejected during authentication");
}

fn extract_credential(parts: &Parts) -> Result<access_keys::PresentedCredential<'_>, ApiError> {
    let credential = if parts.headers.contains_key(AUTHORIZATION) {
        auth::extract_credential(&parts.headers)
    } else {
        let credential = auth::web_session_cookie(&parts.headers);
        if credential.is_some() {
            auth::require_same_origin(&parts.headers)?;
        }
        credential
    };
    credential.ok_or_else(|| {
        let err = YorishiroError::Unauthenticated;
        log_auth_rejection(parts, &err);
        ApiError(err)
    })
}

pub(crate) fn search_token_limiter(
    ctx: &AppContext,
) -> Result<Arc<crate::controllers::middleware::rate_limit::RateLimiter>, ApiError> {
    ctx.shared_store
        .get::<Arc<crate::controllers::middleware::rate_limit::RateLimiter>>()
        .ok_or_else(|| {
            ApiError(YorishiroError::Internal(
                "search token RateLimiter missing".into(),
            ))
        })
}

pub struct AuthContext(pub access_keys::AuthContext);

/// A request-scope validation error the MCP adapter reports as invalid parameters.
#[derive(Clone)]
pub(crate) struct InvalidAuthParameters(pub(crate) String);

/// Marks a rejection produced while resolving the request's credential.
/// The MCP adapter reports these at the protocol level, as the MCP layer does, instead of as a tool result.
#[derive(Clone)]
pub(crate) struct AuthenticationFailure;

fn authentication_rejection(error: YorishiroError) -> Response {
    let invalid_parameters = match &error {
        YorishiroError::ValidationFailed { message, .. } => {
            Some(InvalidAuthParameters(message.clone()))
        }
        _ => None,
    };
    let mut response = ApiError(error).into_response();
    response.extensions_mut().insert(AuthenticationFailure);
    if let Some(parameters) = invalid_parameters {
        response.extensions_mut().insert(parameters);
    }
    response
}

impl<S> FromRequestParts<S> for AuthContext
where
    AppContext: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let presented_key = extract_credential(parts).map_err(IntoResponse::into_response)?;
        let presented_key = if parts
            .extensions
            .get::<crate::controllers::mcp::McpRestRequest>()
            .is_some()
        {
            presented_key.for_mcp()
        } else {
            presented_key
        };

        let app_ctx = AppContext::from_ref(state);

        let headers = auth::header_pairs(&parts.headers).map_err(authentication_rejection)?;
        let ctx = auth::RequestAuth::new(&app_ctx)
            .authenticate_request(
                &presented_key,
                auth::PresentedRequest {
                    method: Some(&parts.method),
                    uri: Some(&parts.uri),
                    headers: &headers,
                },
            )
            .await
            .inspect_err(|err| log_auth_rejection(parts, err))
            .map_err(authentication_rejection)?;

        if parts
            .extensions
            .get::<crate::controllers::mcp::McpRestRequest>()
            .is_none()
            && matches!(presented_key, access_keys::PresentedCredential::Bearer(value) if value.starts_with("YSIA"))
        {
            access_keys::Entity::check_resource(&app_ctx.db, ctx.access_key_id, None)
                .await
                .map_err(authentication_rejection)?;
        }
        Ok(Self(ctx))
    }
}

pub(crate) fn document_authentication(
    _: &mut aide::generate::GenContext,
    operation: &mut aide::openapi::Operation,
) {
    for scheme in [
        "session_bearer",
        "oauth2",
        "basic",
        "bearer_auth",
        "web_session",
    ] {
        let requirement = std::iter::once((scheme.to_owned(), Vec::new())).collect();
        if !operation.security.contains(&requirement) {
            operation.security.push(requirement);
        }
    }
}

impl aide::OperationInput for AuthContext {
    fn operation_input(
        ctx: &mut aide::generate::GenContext,
        operation: &mut aide::openapi::Operation,
    ) {
        document_authentication(ctx, operation);
    }
}
