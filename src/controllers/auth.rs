//! Public account registration and credential-based access key issuance.
//!
//! Both run on `ctx.db` (Loco's own connection, migration role, no RLS scope), same as the admin CLI tasks: no tenant/workspace context exists yet for RLS to scope by.

use crate::controllers::Created;
use axum::Json;
use axum::extract::State;
use axum::http::{
    HeaderMap, HeaderValue, StatusCode,
    header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, PRAGMA, REFERRER_POLICY},
};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::middleware::access_log;
use crate::controllers::middleware::auth::{RequestAuth, extract_credential};
use crate::controllers::openapi::Routes;
use crate::data::tenant_policy;
use crate::dtos::auth::{
    LoginResponse, RootLoginRequest, SignupRequest, SignupResponse, TenantLoginRequest,
    WebLoginResponse,
};
use crate::error::YorishiroError;
use crate::models::access_keys::{CreatedTenantAccessKey, PresentedCredential, SessionSource};
use crate::models::{api_events, tenancy, user_users};

type LoginResult = (HeaderMap, Json<LoginResponse>);

pub(crate) fn credential_response_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers
}

/// The credential a token request presents: HTTP Basic, or the `client_id`/`client_secret` form fields.
///
/// Both forms become one Basic pair, so every token endpoint verifies the key the same way.
pub(crate) fn token_credential(
    headers: &HeaderMap,
    client_id: Option<String>,
    client_secret: Option<String>,
) -> Result<PresentedCredential<'static>, (StatusCode, &'static str)> {
    match (
        headers.contains_key(AUTHORIZATION),
        client_id,
        client_secret,
    ) {
        (true, None, None) => match extract_credential(headers) {
            Some(PresentedCredential::Basic(pair)) => Ok(PresentedCredential::Basic(pair)),
            _ => Err((StatusCode::UNAUTHORIZED, "invalid_client")),
        },
        (false, Some(id), Some(secret))
            if !id.is_empty() && !secret.is_empty() && !id.contains(':') =>
        {
            Ok(PresentedCredential::Basic(format!("{id}:{secret}")))
        }
        (false, None, None) => Err((StatusCode::UNAUTHORIZED, "invalid_client")),
        _ => Err((StatusCode::BAD_REQUEST, "invalid_request")),
    }
}

/// Headers for the pages that collect a password and hand a one-time code to a client.
pub(crate) fn sign_in_page_headers() -> HeaderMap {
    let mut headers = credential_response_headers();
    headers.insert(
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; connect-src 'self'; frame-ancestors 'none'; form-action 'none'; base-uri 'none'",
        ),
    );
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    headers
}

/// Creates a new tenant whose root is the caller, with no workspace yet.
async fn signup(
    State(ctx): State<AppContext>,
    Json(mut body): Json<SignupRequest>,
) -> Result<Created<SignupResponse>, ApiError> {
    let resource_tags = body.take_resource_tags();
    let max_tenants = tenant_policy::cap(&ctx)?;
    let (user, tenant_id) = tenancy::signup_account(
        &ctx.db,
        max_tenants,
        &body.email,
        &body.password,
        resource_tags,
    )
    .await?;
    access_log::attributed(Ok(Some(tenant_id)));

    Ok(Created(SignupResponse {
        user_id: user.id,
        email: user.root_email(),
        tenant_id,
        next_step: "Sign in as root, then create an IAM user and grant it the permissions it needs.",
    }))
}

async fn root_login(
    State(ctx): State<AppContext>,
    Json(body): Json<RootLoginRequest>,
) -> Result<LoginResult, ApiError> {
    access_log::attributed(api_events::tenant_of_email(&ctx.db, &body.email).await);
    let user = user_users::verify_login(&ctx.db, &body.email, &body.password)
        .await?
        .ok_or(YorishiroError::Unauthenticated)?;
    finish_login(&ctx, user, None, None).await
}

async fn tenant_login(
    State(ctx): State<AppContext>,
    Json(body): Json<TenantLoginRequest>,
) -> Result<LoginResult, ApiError> {
    let tenant_id = body.tenant_id;
    access_log::attributed(api_events::existing_tenant(&ctx.db, tenant_id).await);
    let user = user_users::verify_tenant_login(&ctx.db, tenant_id, &body.user_name, &body.password)
        .await?
        .ok_or(YorishiroError::Unauthenticated)?;
    finish_login(&ctx, user, Some(tenant_id), body.duration_seconds).await
}

async fn finish_login(
    ctx: &AppContext,
    user: user_users::Model,
    expected_tenant: Option<uuid::Uuid>,
    duration_seconds: Option<u32>,
) -> Result<LoginResult, ApiError> {
    let (created, tenant_id, expires_in) = issue_password_session(
        ctx,
        &user,
        expected_tenant,
        duration_seconds,
        SessionSource::Password,
    )
    .await?;
    Ok((
        credential_response_headers(),
        Json(LoginResponse {
            access_key: created.plaintext,
            access_key_id: created.id,
            tenant_id,
            user_id: user.id,
            expires_in,
        }),
    ))
}

async fn issue_password_session(
    ctx: &AppContext,
    user: &user_users::Model,
    expected_tenant: Option<uuid::Uuid>,
    duration_seconds: Option<u32>,
    source: SessionSource,
) -> Result<(CreatedTenantAccessKey, uuid::Uuid, u32), ApiError> {
    let hash = user
        .password_hash
        .as_deref()
        .ok_or(YorishiroError::Unauthenticated)?;
    Ok(tenancy::issue_login_session(
        &ctx.db,
        user.id,
        Some(hash),
        expected_tenant,
        duration_seconds,
        Some(source),
    )
    .await?)
}

async fn logout(State(ctx): State<AppContext>, headers: HeaderMap) -> Result<StatusCode, ApiError> {
    use crate::models::access_keys::PresentedCredential::{Bearer, RestOAuth};
    let Some(key @ (Bearer(_) | RestOAuth(_))) = extract_credential(&headers) else {
        return Err(YorishiroError::Unauthenticated.into());
    };
    let headers = crate::controllers::middleware::auth::header_pairs(&headers)?;
    let actor = RequestAuth::new(&ctx)
        .resolve(
            &match key {
                Bearer(_) => key.for_mcp(),
                _ => key,
            },
            &headers,
        )
        .await?;
    crate::models::access_keys::Entity::logout(&ctx.db, &actor).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub fn routes() -> Routes {
    Routes::new()
        .tag("community")
        .prefix("auth")
        .add(
            "/signup",
            aide::axum::routing::post_with(signup, |op| op.id("Signup")),
        )
        .add(
            "/root/login",
            aide::axum::routing::post_with(root_login, |op| {
                op.id("RootLogin").response::<200, Json<LoginResponse>>()
            }),
        )
        .add(
            "/tenant/login",
            aide::axum::routing::post_with(tenant_login, |op| {
                op.id("TenantLogin").response::<200, Json<LoginResponse>>()
            }),
        )
        .add(
            "/logout",
            aide::axum::routing::post_with(logout, |op| {
                op.id("Logout")
                    .description(
                        "Revoke the current password or browser-authorized sign-in. Send its access token as a Bearer token.",
                    )
                    .security_requirement("session_bearer")
                    .response::<204, ()>()
            }),
        )
        .add(
            "/cli/login",
            aide::axum::routing::get_with(browser::page, |op| op.id("CliBrowserLogin")),
        )
        .add(
            "/cli/login.js",
            aide::axum::routing::get(browser::script),
        )
        .add(
            "/cli/approve",
            aide::axum::routing::post_with(browser::approve, |op| {
                op.id("ApproveCliLogin").security_requirement("web_session")
            }),
        )
        .add(
            "/cli/token",
            aide::axum::routing::post_with(browser::exchange, |op| op.id("ExchangeCliLoginCode")),
        )
        .add(
            "/web/root/login",
            aide::axum::routing::post_with(web::root_login, |op| {
                op.id("WebRootLogin")
                    .description(web::LOGIN_DESCRIPTION)
                    .response::<200, Json<WebLoginResponse>>()
            }),
        )
        .add(
            "/web/tenant/login",
            aide::axum::routing::post_with(web::tenant_login, |op| {
                op.id("WebTenantLogin")
                    .description(web::LOGIN_DESCRIPTION)
                    .response::<200, Json<WebLoginResponse>>()
            }),
        )
        .add(
            "/web/logout",
            aide::axum::routing::post_with(web::logout, |op| {
                op.id("WebLogout")
                    .description("Revoke the current browser session and clear its cookie.")
                    .security_requirement("web_session")
                    .response::<204, ()>()
            }),
        )
        .add(
            "/token",
            aide::axum::routing::post_with(token::exchange, |op| {
                op.id("ExchangeAccessToken")
                    .response::<200, Json<token::TokenResponse>>()
            }),
        )
}

pub(crate) mod browser;
mod token;
pub(crate) use token::{token_error, token_error_response};
mod web;
