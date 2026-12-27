//! Registration metadata for public authorization-code clients.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use reqwest::Url;
use serde_json::json;

use super::OAuth;
use crate::controllers::{ApiError, auth::credential_response_headers};
use crate::models::mcp_oauth_clients::Model;

#[derive(serde::Deserialize)]
pub(super) struct Registration {
    redirect_uris: Vec<String>,
    token_endpoint_auth_method: Option<String>,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
}

pub(super) async fn register(
    State(oauth): State<Arc<OAuth>>,
    body: Result<Json<Registration>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Ok(Json(body)) = body else {
        return Ok(registration_error("invalid_client_metadata"));
    };
    if body.token_endpoint_auth_method.as_deref() != Some("none")
        || body
            .grant_types
            .as_deref()
            .is_some_and(|types| !valid_grant_types(types))
        || body
            .response_types
            .as_deref()
            .is_some_and(|types| types != ["code"])
    {
        return Ok(registration_error("invalid_client_metadata"));
    }
    if !(1..=8).contains(&body.redirect_uris.len())
        || !body.redirect_uris.iter().all(|uri| valid_redirect(uri))
    {
        return Ok(registration_error("invalid_redirect_uri"));
    }
    let id = Model::register(&oauth.ctx.db, &body.redirect_uris).await?;
    Ok((
        StatusCode::CREATED,
        credential_response_headers(),
        Json(json!({
            "client_id": id,
            "redirect_uris": body.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
        })),
    )
        .into_response())
}

/// A client must use the authorization code grant and may also ask to refresh.
fn valid_grant_types(types: &[String]) -> bool {
    types.iter().any(|kind| kind == "authorization_code")
        && types
            .iter()
            .all(|kind| matches!(kind.as_str(), "authorization_code" | "refresh_token"))
}

pub(super) fn valid_redirect(raw: &str) -> bool {
    if raw.len() > 2048 {
        return false;
    }
    Url::parse(raw).is_ok_and(|url| {
        let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.as_str() == raw
            && !url.query_pairs().any(|(key, _)| {
                matches!(
                    key.as_ref(),
                    "code" | "state" | "error" | "error_description" | "error_uri"
                )
            })
    })
}

fn registration_error(error: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        credential_response_headers(),
        Json(json!({"error": error})),
    )
        .into_response()
}
