//! Same-origin browser sign-in and sign-out.

use axum::Json;
use axum::extract::State;
use axum::http::header::SET_COOKIE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::controllers::ApiError;
use crate::controllers::middleware::access_log;
use crate::controllers::middleware::auth::{
    RequestAuth, WEB_SESSION_COOKIE, header_pairs, require_same_origin, web_session_cookie,
};
use crate::dtos::auth::{RootLoginRequest, WebLoginResponse, WebTenantLoginRequest};
use crate::error::YorishiroError;
use crate::models::access_keys::{Entity, SessionSource};
use crate::models::{api_events, user_users};

pub(super) const LOGIN_DESCRIPTION: &str =
    "Sign in over same-origin HTTPS and receive an HttpOnly session cookie.";
type LoginResult = (HeaderMap, Json<WebLoginResponse>);

pub(super) async fn root_login(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Json(body): Json<RootLoginRequest>,
) -> Result<LoginResult, ApiError> {
    require_same_origin(&headers)?;
    access_log::attributed(api_events::tenant_of_email(&ctx.db, &body.email).await);
    let user = user_users::verify_login(&ctx.db, &body.email, &body.password)
        .await?
        .ok_or(YorishiroError::Unauthenticated)?;
    login(&ctx, &user, None).await
}

pub(super) async fn tenant_login(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Json(body): Json<WebTenantLoginRequest>,
) -> Result<LoginResult, ApiError> {
    require_same_origin(&headers)?;
    access_log::attributed(api_events::existing_tenant(&ctx.db, body.tenant_id).await);
    let user =
        user_users::verify_tenant_login(&ctx.db, body.tenant_id, &body.user_name, &body.password)
            .await?
            .ok_or(YorishiroError::Unauthenticated)?;
    login(&ctx, &user, Some(body.tenant_id)).await
}

async fn login(
    ctx: &AppContext,
    user: &user_users::Model,
    expected_tenant: Option<Uuid>,
) -> Result<LoginResult, ApiError> {
    let (session, tenant_id, expires_in) =
        super::issue_password_session(ctx, user, expected_tenant, None, SessionSource::WebPassword)
            .await?;
    Ok((
        cookie_response(&session.plaintext, expires_in)?,
        Json(WebLoginResponse {
            tenant_id,
            user_id: user.id,
            expires_in,
        }),
    ))
}

pub(super) async fn logout(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
) -> Result<(StatusCode, HeaderMap), ApiError> {
    require_same_origin(&headers)?;
    let session = web_session_cookie(&headers).ok_or(YorishiroError::Unauthenticated)?;
    let actor = RequestAuth::new(&ctx)
        .resolve(&session, &header_pairs(&headers)?)
        .await?;
    Entity::logout(&ctx.db, &actor).await?;
    Ok((StatusCode::NO_CONTENT, cookie_response("", 0)?))
}

fn cookie_response(secret: &str, max_age: u32) -> Result<HeaderMap, YorishiroError> {
    let mut headers = super::credential_response_headers();
    let mut cookie = HeaderValue::try_from(format!(
        "{WEB_SESSION_COOKIE}={secret}; Path=/; Secure; HttpOnly; SameSite=Strict; Max-Age={max_age}"
    ))
    .map_err(|_| {
        YorishiroError::Internal("the web session cookie is not a valid header value".into())
    })?;
    cookie.set_sensitive(true);
    headers.insert(SET_COOKIE, cookie);
    Ok(headers)
}
