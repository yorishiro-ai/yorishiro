//! Each tenant's identity provider, and `GET /auth/oauth/authorize|callback`, the OIDC sign-in of its IAM users.
//!
//! All routes carry the licence gate.
//! A sign-in never creates anything: it issues a key to the existing IAM user the provider's claim names.

pub mod state_token;

use std::time::Duration;

use crate::YorishiroError;
use crate::controllers::ApiError;
use crate::controllers::extractors::AuthContext;
use crate::controllers::mcp::document_tool;
use crate::controllers::openapi::Routes;
use crate::error::ResultExt;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{AppendHeaders, IntoResponse, Redirect, Response};
use loco_rs::app::AppContext;
use uuid::Uuid;

use crate::edition::ee::dtos::oauth::{
    AuthorizeParams, CallbackParams, CallbackPath, IdentityProvider, SetIdentityProviderRequest,
};
use crate::edition::ee::models::tenant_identity_providers;
use crate::edition::ee::services::oauth::{self, OAuthConfig, discovery::ReqwestOAuthHttp};

/// Name of the CSRF cookie `authorize` sets and `callback` reads back.
const CSRF_COOKIE_NAME: &str = "ysr_oauth_csrf";
const LOGIN_FAILED: &str = "/#/login?error=oauth_failed";

fn not_configured() -> ApiError {
    YorishiroError::not_found("no identity provider is configured").into()
}

/// Reads `name`'s value out of the request's `Cookie` header, if present.
fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    raw.split(';').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key.trim() == name && !value.trim().is_empty()).then(|| value.trim().to_string())
    })
}

/// The `Set-Cookie` value of the CSRF cookie: `HttpOnly`, `SameSite=Lax`, scoped to the callback path only, and `Secure` when asked.
/// An empty value with `max_age` 0 clears the cookie on the same path it was set with.
fn csrf_cookie(value: &str, max_age: i64, secure: bool) -> String {
    let secure_attr = if secure { "; Secure" } else { "" };
    format!(
        "{CSRF_COOKIE_NAME}={value}; HttpOnly; SameSite=Lax; Path=/auth/oauth/callback; Max-Age={max_age}{secure_attr}"
    )
}

/// The client for one tenant's identity provider, with the deadline of each call.
fn provider_client(ctx: &AppContext) -> Result<ReqwestOAuthHttp, YorishiroError> {
    let settings = crate::data::settings::configured(ctx).internal()?;
    Ok(ReqwestOAuthHttp::new(
        Duration::from_secs(settings.http_timeouts.oauth_discovery_seconds.get()),
        &settings.provider_allowed_networks,
    ))
}

/// Without a credential master key no client secret can have been stored, so no tenant has a provider.
fn signing_key(ctx: &AppContext) -> Result<Vec<u8>, ApiError> {
    let settings = crate::data::settings::configured(ctx).internal()?;
    let master = settings
        .credentials
        .secret_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(not_configured)?;
    Ok(crate::edition::ee::data::hmac_sign::sign(
        master.as_bytes(),
        b"yorishiro oauth state signing key v2",
    )
    .into_bytes())
}

/// The tenant's provider, or `404` when it has none.
async fn tenant_config(
    ctx: &AppContext,
    tenant_id: Uuid,
    state_signing_key: Vec<u8>,
) -> Result<OAuthConfig, ApiError> {
    let provider = tenant_identity_providers::find(&ctx.db, tenant_id)
        .await?
        .ok_or_else(not_configured)?;
    Ok(OAuthConfig {
        issuer_url: provider.issuer_url,
        client_id: provider.client_id,
        client_secret: crate::edition::ee::models::workspace_embedding_keys::open_api_key(
            provider.client_secret,
        )?,
        // One redirect URI per tenant, so a provider cannot have another tenant's authorization code delivered to it.
        redirect_uri: format!(
            "{}/{tenant_id}",
            crate::edition::ee::data::oauth::redirect_uri(&ctx.config)?.trim_end_matches('/')
        ),
        state_signing_key,
        username_claim: provider.username_claim,
    })
}

/// `GET /auth/oauth/authorize?tenant_id=...`: starts the login flow by redirecting the browser to the tenant's identity provider.
/// Also sets the CSRF cookie that `callback` checks the returning `state` against: without it, `state`'s HMAC signature alone only proves this server issued *some* state, not that the browser presenting it at callback time is the one that started this flow.
async fn authorize(
    State(ctx): State<AppContext>,
    Query(params): Query<AuthorizeParams>,
) -> Result<Response, ApiError> {
    let config = tenant_config(&ctx, params.tenant_id, signing_key(&ctx)?).await?;

    let redirect =
        oauth::build_authorize_redirect(&config, params.tenant_id, &provider_client(&ctx)?)
            .await
            .inspect_err(
                |err| tracing::error!(error = %err, "failed to build OAuth authorize URL"),
            )?;

    let set_cookie = csrf_cookie(
        &redirect.csrf_cookie_value,
        state_token::STATE_TTL_SECS,
        config.redirect_uri.starts_with("https://"),
    );

    Ok((
        AppendHeaders([(header::SET_COOKIE, set_cookie)]),
        Redirect::to(&redirect.url),
    )
        .into_response())
}

/// `GET /auth/oauth/callback/{tenant_id}`: the redirect target of that tenant's identity provider.
/// Verifies the identity and issues an access key to the tenant's IAM user it names, returned in a URL fragment to keep it out of access logs and `Referer` headers.
async fn callback(
    State(ctx): State<AppContext>,
    Path(CallbackPath { tenant_id }): Path<CallbackPath>,
    headers: HeaderMap,
    Query(params): Query<CallbackParams>,
) -> Result<Response, ApiError> {
    let csrf_cookie_value = read_cookie(&headers, CSRF_COOKIE_NAME);
    let clear_cookie = csrf_cookie("", 0, false);

    if params.error.is_some() {
        tracing::warn!("identity provider returned an error on the OAuth callback");
        return Ok(login_redirect(LOGIN_FAILED, clear_cookie));
    }

    let (Some(code), Some(request_state)) = (params.code, params.state) else {
        return Ok(login_redirect(LOGIN_FAILED, clear_cookie));
    };

    let signing_key = signing_key(&ctx)?;
    let verified = oauth::verify_state(&signing_key, &request_state, csrf_cookie_value.as_deref())?;
    // A response for another tenant's flow is dropped before its code is sent anywhere (OAuth mix-up).
    if verified.tenant_id != tenant_id {
        tracing::warn!("OAuth callback rejected: the state belongs to another tenant");
        return Err(YorishiroError::Unauthenticated.into());
    }
    crate::controllers::middleware::access_log::attributed(Ok(Some(tenant_id)));
    let config = tenant_config(&ctx, tenant_id, signing_key).await?;

    let user_name = oauth::handle_callback(
        &config,
        &code,
        &verified.pkce_verifier,
        &provider_client(&ctx)?,
    )
    .await?;

    let user_id = tenant_identity_providers::find_user(&ctx.db, tenant_id, &user_name)
        .await?
        .ok_or_else(|| {
            tracing::warn!("OAuth sign-in names no IAM user of the tenant");
            YorishiroError::Unauthenticated
        })?;

    let (created, _) =
        crate::models::tenancy::issue_login_key(&ctx.db, user_id, None, Some(tenant_id)).await?;
    // Generated keys contain only alphanumeric characters and underscores, so no fragment encoding is needed.
    let location = format!("/#access_key={}", created.plaintext);
    Ok(login_redirect(&location, clear_cookie))
}

fn login_redirect(location: &str, clear_cookie: String) -> Response {
    (
        StatusCode::FOUND,
        AppendHeaders([
            (header::LOCATION, location.to_string()),
            (header::SET_COOKIE, clear_cookie),
            // The success location carries the access key.
            (header::CACHE_CONTROL, "no-store".to_string()),
        ]),
    )
        .into_response()
}

/// `PUT /api/tenants/current/identity-provider`
async fn set_identity_provider(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
    Json(body): Json<SetIdentityProviderRequest>,
) -> Result<axum::response::NoContent, ApiError> {
    tenant_identity_providers::configure(&ctx, &actor, body).await?;
    Ok(axum::response::NoContent)
}

/// `GET /api/tenants/current/identity-provider`
async fn get_identity_provider(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<Json<IdentityProvider>, ApiError> {
    let provider = tenant_identity_providers::get_as(&ctx.db, &actor).await?;
    Ok(Json(IdentityProvider {
        issuer_url: provider.issuer_url,
        client_id: provider.client_id,
        username_claim: provider.username_claim,
    }))
}

/// `DELETE /api/tenants/current/identity-provider`
async fn delete_identity_provider(
    State(ctx): State<AppContext>,
    AuthContext(actor): AuthContext,
) -> Result<axum::response::NoContent, ApiError> {
    tenant_identity_providers::remove(&ctx.db, &actor).await?;
    Ok(axum::response::NoContent)
}

pub fn routes() -> Routes {
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("auth/oauth")
        .add(
            "/authorize",
            aide::axum::routing::get_with(authorize, |op| {
                op.id("AuthorizeOAuth").response_with::<302, (), _>(|op| {
                    op.description("Redirects to the tenant's identity provider")
                })
            }),
        )
        // The identity provider redirects the browser with `GET`, so the callback cannot be a `POST`, yet it issues a login key.
        .add_write_on_read(
            "/callback/{tenant_id}",
            aide::axum::routing::get_with(callback, |op| {
                op.id("HandleOAuthCallback")
                    .response_with::<302, (), _>(|op| {
                        op.description("Redirects to the application login result")
                    })
                    .response::<400, Json<crate::controllers::openapi::ApiErrorBody>>()
                    .response_with::<403, (), _>(|op| op.description("Sign-in denied"))
            }),
        )
}

pub fn identity_provider_routes() -> Routes {
    Routes::new()
        .gated()
        .tag("enterprise")
        .prefix("api/tenants/current")
        .add(
            "/identity-provider",
            aide::axum::routing::put_with(set_identity_provider, |op| {
                document_tool(
                    op.id("UpdateIdentityProvider"),
                    "update_identity_provider",
                    "Set the tenant's OIDC identity provider. Its IAM users then sign in when the provider's username_claim equals their user name.",
                )
            }),
        )
        .add(
            "/identity-provider",
            aide::axum::routing::get_with(get_identity_provider, |op| {
                document_tool(
                    op.id("GetIdentityProvider"),
                    "get_identity_provider",
                    "Read the tenant's identity provider without its client secret. Returns not found when none is configured.",
                )
            }),
        )
        .add(
            "/identity-provider",
            aide::axum::routing::delete_with(delete_identity_provider, |op| {
                document_tool(
                    op.id("DeleteIdentityProvider"),
                    "delete_identity_provider",
                    "Remove the tenant's identity provider, so no one signs in through it; issued keys keep working.",
                )
            }),
        )
}
