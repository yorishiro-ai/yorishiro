use axum::Json;
use axum::extract::{Form, State, rejection::FormRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::middleware::auth::RequestAuth;
use crate::dtos::auth::SessionCredentialParts;
use crate::error::YorishiroError;
use crate::models::access_keys::Entity;

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub(super) struct TokenRequest {
    grant_type: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    duration_seconds: Option<u32>,
    scope: Option<String>,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(super) struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u32,
    #[serde(flatten)]
    credentials: SessionCredentialParts,
}

pub(super) async fn exchange(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Response {
    match exchange_token(&ctx, &headers, form).await {
        Ok(token) => (super::credential_response_headers(), Json(token)).into_response(),
        Err((status, code)) => token_error_response(status, code),
    }
}

async fn exchange_token(
    ctx: &AppContext,
    headers: &HeaderMap,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Result<TokenResponse, (StatusCode, &'static str)> {
    let invalid_request = (StatusCode::BAD_REQUEST, "invalid_request");
    let Form(form) = form.map_err(|_| invalid_request)?;
    if form.grant_type != "client_credentials" {
        return Err((StatusCode::BAD_REQUEST, "unsupported_grant_type"));
    }
    if form.scope.is_some_and(|scope| !scope.is_empty()) {
        return Err((StatusCode::BAD_REQUEST, "invalid_scope"));
    }
    let credential = super::token_credential(headers, form.client_id, form.client_secret)?;
    let caller = match RequestAuth::new(ctx).authenticate(&credential, &[]).await {
        Ok(caller) => caller,
        Err(error) => {
            // A form-field credential is not in the headers the audit layer reads.
            crate::controllers::middleware::access_log::rejected_credential(&ctx.db, &credential)
                .await;
            return Err(token_error(&error));
        }
    };
    let (key, expires_in) =
        Entity::exchange_long_term_key(&ctx.db, &caller, form.duration_seconds, None)
            .await
            .map_err(|error| token_error(&error))?;
    Ok(TokenResponse {
        credentials: SessionCredentialParts::try_from(&key).map_err(|error| token_error(&error))?,
        access_token: key.plaintext,
        token_type: "Bearer",
        expires_in,
    })
}

pub(crate) fn token_error(error: &YorishiroError) -> (StatusCode, &'static str) {
    crate::controllers::middleware::access_log::failed(error);
    match error {
        YorishiroError::ValidationFailed { .. } => (StatusCode::BAD_REQUEST, "invalid_request"),
        YorishiroError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "server_error"),
        _ => (StatusCode::UNAUTHORIZED, "invalid_client"),
    }
}

/// The RFC 6749 error envelope, shared with the OAuth token endpoint.
pub(crate) fn token_error_response(status: StatusCode, error: &'static str) -> Response {
    let mut headers = super::credential_response_headers();
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Yorishiro\""),
        );
    }
    (status, headers, Json(serde_json::json!({ "error": error }))).into_response()
}
