use axum::Json;
use axum::extract::{Form, State, rejection::FormRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::middleware::auth::{RequestAuth, extract_credential};
use crate::error::YorishiroError;
use crate::models::access_keys::{Entity, PresentedCredential};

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
    /// The same session split the way an AWS SDK takes credentials.
    access_key_id: String,
    secret_access_key: String,
    session_token: String,
}

pub(super) async fn exchange(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Response {
    match exchange_token(&ctx, &headers, form).await {
        Ok(token) => (super::credential_response_headers(), Json(token)).into_response(),
        Err((status, code)) => {
            let mut headers = super::credential_response_headers();
            if status == StatusCode::UNAUTHORIZED {
                headers.insert(
                    header::WWW_AUTHENTICATE,
                    HeaderValue::from_static("Basic realm=\"Yorishiro\""),
                );
            }
            (status, headers, Json(serde_json::json!({"error":code}))).into_response()
        }
    }
}

async fn exchange_token(
    ctx: &AppContext,
    headers: &HeaderMap,
    form: Result<Form<TokenRequest>, FormRejection>,
) -> Result<TokenResponse, (StatusCode, &'static str)> {
    let invalid_request = (StatusCode::BAD_REQUEST, "invalid_request");
    let invalid_client = (StatusCode::UNAUTHORIZED, "invalid_client");
    let Form(form) = form.map_err(|_| invalid_request)?;
    if form.grant_type != "client_credentials" {
        return Err((StatusCode::BAD_REQUEST, "unsupported_grant_type"));
    }
    if form.scope.is_some_and(|scope| !scope.is_empty()) {
        return Err((StatusCode::BAD_REQUEST, "invalid_scope"));
    }
    let credential = match (
        headers.contains_key(header::AUTHORIZATION),
        form.client_id,
        form.client_secret,
    ) {
        (true, None, None) => match extract_credential(headers) {
            Some(credential @ PresentedCredential::Basic(_)) => credential,
            _ => return Err(invalid_client),
        },
        (false, Some(id), Some(secret))
            if !id.is_empty() && !secret.is_empty() && !id.contains(':') =>
        {
            PresentedCredential::Basic(format!("{id}:{secret}"))
        }
        (false, None, None) => return Err(invalid_client),
        _ => return Err(invalid_request),
    };
    let caller = RequestAuth::new(ctx)
        .authenticate(&credential, &[])
        .await
        .map_err(|error| token_error(&error))?;
    let (key, expires_in) = Entity::exchange_long_term_key(&ctx.db, &caller, form.duration_seconds)
        .await
        .map_err(|error| token_error(&error))?;
    let (access_key_id, secret_access_key, session_token) = key.parts();
    let access_key_id = access_key_id.to_owned();
    let secret_access_key = secret_access_key.to_owned();
    let session_token = session_token.to_owned();
    Ok(TokenResponse {
        access_token: key.plaintext,
        token_type: "Bearer",
        expires_in,
        access_key_id,
        secret_access_key,
        session_token,
    })
}

fn token_error(error: &YorishiroError) -> (StatusCode, &'static str) {
    crate::controllers::middleware::access_log::failed(error);
    match error {
        YorishiroError::ValidationFailed { .. } => (StatusCode::BAD_REQUEST, "invalid_request"),
        YorishiroError::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "server_error"),
        _ => (StatusCode::UNAUTHORIZED, "invalid_client"),
    }
}
