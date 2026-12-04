//! Public account registration and credential-based access key issuance.
//!
//! Both run on `ctx.db` (Loco's own connection, migration role, no RLS scope), same as the admin CLI tasks: no tenant/workspace context exists yet for RLS to scope by.

use crate::controllers::Created;
use crate::error::OptionExt;
use axum::Json;
use axum::extract::State;
use axum::http::{
    HeaderMap, HeaderValue,
    header::{CACHE_CONTROL, PRAGMA},
};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::openapi::Routes;
use crate::dtos::auth::{
    LoginResponse, RootLoginRequest, SignupRequest, SignupResponse, TenantLoginRequest,
};
use crate::error::YorishiroError;
use crate::models::{tenancy, user_users};

type LoginResult = (HeaderMap, Json<LoginResponse>);

fn credential_response_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(PRAGMA, HeaderValue::from_static("no-cache"));
    headers
}

/// Creates a new tenant whose root is the caller, with no workspace yet.
async fn signup(
    State(ctx): State<AppContext>,
    Json(body): Json<SignupRequest>,
) -> Result<Created<SignupResponse>, ApiError> {
    let max_tenants = ctx
        .shared_store
        .get::<crate::data::tenant_policy::TenantCap>()
        .or_internal("tenant cap policy missing")?
        .resolve();
    let (user, tenant_id) = tenancy::signup_account(
        &ctx.db,
        max_tenants,
        &body.email,
        &body.password,
        body.display_name.as_deref(),
    )
    .await?;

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
    let hash = user
        .password_hash
        .as_deref()
        .ok_or(YorishiroError::Unauthenticated)?;
    let (created, tenant_id, expires_in) = tenancy::issue_login_session(
        &ctx.db,
        user.id,
        Some(hash),
        expected_tenant,
        duration_seconds,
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
            "/token",
            aide::axum::routing::post_with(token::exchange, |op| {
                op.id("ExchangeAccessToken")
                    .response::<200, Json<token::TokenResponse>>()
            }),
        )
}

mod token;
