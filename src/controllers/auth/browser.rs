//! Browser approval and exchange for interactive clients.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Html;
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::middleware::auth::{
    RequestAuth, header_pairs, require_same_origin, web_session_cookie,
};
use crate::error::YorishiroError;
use crate::models::access_keys::{CLIENT_SESSION_SECONDS, Entity};

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub(super) struct Approval {
    challenge: String,
    /// The user the page signed in as; a cookie replaced by another sign-in must not approve this code.
    user_id: uuid::Uuid,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(super) struct ApprovedCode {
    code: String,
}

#[derive(serde::Deserialize, schemars::JsonSchema)]
pub(super) struct Exchange {
    code: String,
    verifier: String,
}

#[derive(serde::Serialize, schemars::JsonSchema)]
pub(super) struct CliTokenResponse {
    access_token: String,
    session_id: uuid::Uuid,
    token_type: &'static str,
    expires_in: u32,
}

pub(crate) async fn page() -> (HeaderMap, Html<&'static str>) {
    let mut headers = super::credential_response_headers();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'",
        ),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    (headers, Html(include_str!("browser.html")))
}

pub(super) async fn script() -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("browser.js"),
    )
}

pub(super) async fn approve(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<(HeaderMap, Json<ApprovedCode>), ApiError> {
    require_same_origin(&headers)?;
    let cookie = web_session_cookie(&headers).ok_or(YorishiroError::Unauthenticated)?;
    let actor = RequestAuth::new(&ctx)
        .resolve(&cookie, &header_pairs(&headers)?)
        .await?;
    if actor.user_id != Some(body.user_id) {
        return Err(YorishiroError::Unauthenticated.into());
    }
    let code = Entity::approve_browser_code(&ctx.db, &actor, &body.challenge, None).await?;
    Ok((
        super::credential_response_headers(),
        Json(ApprovedCode { code }),
    ))
}

pub(super) async fn exchange(
    State(ctx): State<AppContext>,
    Json(body): Json<Exchange>,
) -> Result<(HeaderMap, Json<CliTokenResponse>), ApiError> {
    let session = Entity::redeem_browser_code(&ctx.db, &body.code, &body.verifier, None).await?;
    Ok((
        super::credential_response_headers(),
        Json(CliTokenResponse {
            access_token: session.plaintext,
            session_id: session.id,
            token_type: "Bearer",
            expires_in: CLIENT_SESSION_SECONDS,
        }),
    ))
}
