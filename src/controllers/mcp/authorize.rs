//! Authenticating a request's credential; the active IAM policy authorizes each tool call.

use super::{
    AppContext, AuthContext, CallToolResult, ErrorData, Parts, YorishiroError, auth,
    err_to_tool_result,
};

pub(crate) enum VerifyOutcome {
    Verified(AuthContext),
    Denied(CallToolResult),
}

fn extract_credential(
    parts: &Parts,
) -> Result<crate::models::access_keys::PresentedCredential<'_>, ErrorData> {
    auth::extract_credential(&parts.headers).ok_or_else(|| {
        crate::controllers::middleware::access_log::denied();
        ErrorData::invalid_request("missing or malformed Authorization header", None)
    })
}

pub(super) fn header_error(error: YorishiroError) -> ErrorData {
    match error {
        YorishiroError::ValidationFailed { message, .. } => {
            ErrorData::invalid_params(message, None)
        }
        error => crate::error::mcp_internal(error),
    }
}

pub(super) async fn attribute_public_request(ctx: &AppContext, parts: &Parts) {
    let Some(key) = auth::extract_credential(&parts.headers) else {
        return;
    };
    if let Ok(headers) = auth::header_pairs(&parts.headers) {
        // Public methods still work anonymously if the supplied credential cannot be resolved.
        let _ = auth::RequestAuth::new(ctx).resolve(&key, &headers).await;
    }
}

pub(crate) async fn verify(ctx: &AppContext, parts: &Parts) -> Result<VerifyOutcome, ErrorData> {
    let presented_key = extract_credential(parts)?;
    let headers = auth::header_pairs(&parts.headers).map_err(header_error)?;

    match auth::RequestAuth::new(ctx)
        .resolve(&presented_key, &headers)
        .await
        .inspect_err(|error| {
            tracing::warn!(%error, "MCP request rejected during authentication");
        }) {
        Ok(current) => {
            crate::models::access_keys::Entity::touch_authenticated(ctx, &current)
                .await
                .map_err(crate::error::mcp_internal)?;
            Ok(VerifyOutcome::Verified(current))
        }
        Err(err @ (YorishiroError::AccessDenied { .. } | YorishiroError::NotFound { .. })) => {
            Ok(VerifyOutcome::Denied(err_to_tool_result(err)))
        }
        Err(YorishiroError::Unauthenticated) => {
            crate::controllers::middleware::access_log::denied();
            Err(ErrorData::invalid_request("authentication failed", None))
        }
        Err(YorishiroError::ValidationFailed { message, .. }) => {
            Err(ErrorData::invalid_params(message, None))
        }
        Err(err) => Err(crate::error::mcp_internal(err)),
    }
}
