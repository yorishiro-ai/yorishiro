//! Authenticating a request's credential; the active IAM policy authorizes each tool call.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use super::oauth::{OAuth, challenge_response};
use crate::controllers::ApiError;
use crate::controllers::middleware::access_log;
use crate::models::access_keys::{Entity, PresentedCredential, WORKSPACE_HEADER};

use super::{
    AppContext, AuthContext, CallToolResult, ErrorData, Parts, YorishiroError, auth,
    err_to_tool_result,
};

pub(crate) enum VerifyOutcome {
    Verified(AuthContext),
    Denied(CallToolResult),
}

pub(super) fn header_error(error: YorishiroError) -> ErrorData {
    match error {
        YorishiroError::ValidationFailed { message, .. } => {
            ErrorData::invalid_params(message, None)
        }
        error => crate::error::mcp_internal(error),
    }
}

/// Every `/mcp` request, `initialize` included, needs a usable credential, so nobody anonymous can open a session.
///
/// With OAuth on, a refusal names the resource metadata so a client can discover how to sign in.
/// An expired or revoked credential is refused here as well: a JSON-RPC error inside a 200 would not start the client's reauthorization.
pub(super) async fn require_credential(
    State((app, oauth)): State<(AppContext, Option<Arc<OAuth>>)>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let target = match &oauth {
        Some(oauth) => match oauth.target(headers, request.uri()) {
            Some(target) => Some(target),
            None => return StatusCode::BAD_REQUEST.into_response(),
        },
        None => None,
    };
    let challenge = target.map_or_else(
        || "Bearer".to_owned(),
        |target| {
            format!(
                "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
                target.trim_end_matches("/mcp")
            )
        },
    );
    let Some(credential) = auth::extract_credential(headers).map(PresentedCredential::for_mcp)
    else {
        return challenge_response(&challenge);
    };
    // The tool layer reports a bad workspace or tenant selection, so only the credential is checked here.
    let pairs: Vec<(String, String)> = auth::header_pairs(headers)
        .unwrap_or_default()
        .into_iter()
        .filter(|(name, _)| name != WORKSPACE_HEADER && name != "x-tenant-id")
        .collect();
    let authenticated = match auth::RequestAuth::new(&app)
        .resolve(&credential, &pairs)
        .await
    {
        Ok(actor) => match target {
            Some(target) => {
                Entity::check_resource(&app.db, actor.access_key_id, Some(target)).await
            }
            None => Ok(()),
        },
        Err(error) => Err(error),
    };
    match authenticated {
        Ok(()) => {}
        Err(YorishiroError::Unauthenticated) => {
            access_log::rejected_credential(&app.db, &credential).await;
            access_log::denied();
            return challenge_response(&challenge);
        }
        Err(error @ YorishiroError::Internal(_)) => return ApiError(error).into_response(),
        // The key is genuine; the tool layer reports why it cannot act, such as a disabled tenant.
        Err(_) => access_log::rejected_credential(&app.db, &credential).await,
    }
    next.run(request).await
}

pub(super) async fn attribute_public_request(ctx: &AppContext, parts: &Parts) {
    let Some(key) = auth::extract_credential(&parts.headers) else {
        return;
    };
    if let Ok(headers) = auth::header_pairs(&parts.headers) {
        // The method row names the caller when the credential resolves; the transport already refused an unusable one.
        let _ = auth::RequestAuth::new(ctx)
            .resolve(&key.for_mcp(), &headers)
            .await;
    }
}

pub(crate) async fn verify(ctx: &AppContext, parts: &Parts) -> Result<VerifyOutcome, ErrorData> {
    let presented_key = auth::extract_credential(&parts.headers)
        .map(PresentedCredential::for_mcp)
        .ok_or_else(|| {
            access_log::denied();
            ErrorData::invalid_request("missing or malformed Authorization header", None)
        })?;
    let headers = auth::header_pairs(&parts.headers).map_err(header_error)?;

    match auth::RequestAuth::new(ctx)
        .authenticate(&presented_key, &headers)
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, "MCP request rejected during authentication");
        }) {
        Ok(current) => Ok(VerifyOutcome::Verified(current)),
        Err(YorishiroError::Unauthenticated) => {
            access_log::denied();
            Err(ErrorData::invalid_request("authentication failed", None))
        }
        Err(YorishiroError::ValidationFailed { message, .. }) => {
            Err(ErrorData::invalid_params(message, None))
        }
        Err(err @ YorishiroError::Internal(_)) => Err(crate::error::mcp_internal(err)),
        Err(err) => Ok(VerifyOutcome::Denied(err_to_tool_result(err))),
    }
}
