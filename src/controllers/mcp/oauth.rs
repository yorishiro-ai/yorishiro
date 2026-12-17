//! MCP authorization: OAuth 2.1 authorization-code flow with PKCE for statically registered public clients.
//!
//! The sign-in and one-time code reuse the browser approval model; the token is a short-lived `YSMC` session usable only on MCP.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use loco_rs::app::AppContext;
use serde_json::json;

use crate::controllers::ApiError;
use crate::controllers::middleware::auth::{
    RequestAuth, header_pairs, require_same_origin, web_session_cookie,
};
use crate::data::settings::McpOAuth;
use crate::error::YorishiroError;
use crate::models::access_keys::{CLIENT_SESSION_SECONDS, Entity};
use crate::models::mcp_oauth_clients;

mod registration;

/// Marks a REST request issued by an MCP tool, which may carry an MCP-only session.
#[derive(Clone)]
pub(crate) struct McpRestRequest;

pub(super) struct OAuth {
    ctx: AppContext,
    origin: String,
    clients: BTreeMap<String, String>,
    dynamic_registration: bool,
}

impl OAuth {
    pub(super) fn new(ctx: AppContext, settings: McpOAuth) -> Result<Self, String> {
        let origin = reqwest::Url::parse(&settings.origin).map_err(|e| e.to_string())?;
        if !matches!(origin.scheme(), "https" | "http")
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err("settings.mcp.oauth.origin must be an origin".into());
        }
        for redirect in settings.clients.values() {
            let url = reqwest::Url::parse(redirect).map_err(|e| e.to_string())?;
            let loopback = matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
            if url.fragment().is_some() || !(url.scheme() == "https" || loopback) {
                return Err("redirect URIs must be HTTPS or loopback".into());
            }
        }
        Ok(Self {
            ctx,
            origin: origin.origin().ascii_serialization(),
            clients: settings.clients,
            dynamic_registration: settings.dynamic_registration,
        })
    }

    pub(super) fn mount(self, router: Router, transport: Router) -> Router {
        let state = Arc::new(self);
        let mut oauth = Router::new()
            .route(
                "/.well-known/oauth-protected-resource",
                get(protected_resource),
            )
            .route(
                "/.well-known/oauth-protected-resource/mcp",
                get(protected_resource),
            )
            .route(
                "/.well-known/oauth-authorization-server",
                get(authorization_server),
            )
            .route("/auth/mcp/authorize", get(authorize))
            .route("/auth/mcp/authorize.js", get(script))
            .route("/auth/mcp/approve", post(approve))
            .route("/auth/mcp/token", post(token));
        if state.dynamic_registration {
            oauth = oauth.route("/auth/mcp/register", post(registration::register));
        }
        let oauth = oauth.with_state(Arc::clone(&state));
        let challenge = format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            state.origin
        );
        // With OAuth on, a request that names neither a credential nor a session is challenged so a client can discover how to sign in.
        // An expired or invalid MCP session is challenged here too: a JSON-RPC error inside a 200 would not start the client's reauthorization.
        let app = state.ctx.clone();
        let transport = transport.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let challenge = challenge.clone();
                let app = app.clone();
                async move {
                    let headers = request.headers();
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|value| value.strip_prefix("Bearer "))
                        .filter(|token| token.starts_with("YSMC"))
                        .map(str::to_owned);
                    let pairs = header_pairs(headers).unwrap_or_default();
                    let named = headers.contains_key(header::AUTHORIZATION)
                        || headers.contains_key("mcp-session-id");
                    if let Some(token) = token {
                        let Some(authenticator) = app
                            .shared_store
                            .get::<Arc<dyn crate::controllers::middleware::auth::Authenticator>>()
                        else {
                            return challenge_response(&challenge);
                        };
                        let outcome = authenticator
                            .authenticate(
                                &app,
                                &crate::models::access_keys::PresentedCredential::Bearer(&token)
                                    .for_mcp(),
                                &pairs,
                            )
                            .await;
                        // Only an unusable credential starts reauthorization; the tool layer reports header and internal errors.
                        if matches!(outcome, Err(YorishiroError::Unauthenticated)) {
                            return challenge_response(&challenge);
                        }
                    } else if !named {
                        return challenge_response(&challenge);
                    }
                    next.run(request).await
                }
            },
        ));
        router.nest("/mcp", transport).merge(oauth)
    }

    async fn binding(&self, client_id: &str, redirect_uri: &str) -> Result<String, YorishiroError> {
        // A client's redirect is matched exactly against its registration.
        let matches = if let Some(registered) = self.clients.get(client_id) {
            registered == redirect_uri
        } else if self.dynamic_registration {
            mcp_oauth_clients::Model::matches(&self.ctx.db, client_id, redirect_uri).await?
        } else {
            false
        };
        if !matches {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(format!("{client_id}\n{redirect_uri}"))
    }
}

fn challenge_response(challenge: &str) -> Response {
    let mut response = StatusCode::UNAUTHORIZED.into_response();
    if let Ok(value) = HeaderValue::from_str(challenge) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    response
}

async fn protected_resource(State(oauth): State<Arc<OAuth>>) -> Json<serde_json::Value> {
    Json(json!({
        "resource": format!("{}/mcp", oauth.origin),
        "authorization_servers": [oauth.origin],
        "bearer_methods_supported": ["header"],
    }))
}

async fn authorization_server(State(oauth): State<Arc<OAuth>>) -> Json<serde_json::Value> {
    let mut metadata = json!({
        "issuer": oauth.origin,
        "authorization_endpoint": format!("{}/auth/mcp/authorize", oauth.origin),
        "token_endpoint": format!("{}/auth/mcp/token", oauth.origin),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
    });
    if oauth.dynamic_registration {
        metadata["registration_endpoint"] = json!(format!("{}/auth/mcp/register", oauth.origin));
    }
    Json(metadata)
}

#[derive(serde::Deserialize)]
struct AuthorizeQuery {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    code_challenge_method: String,
    state: Option<String>,
}

/// RFC 6749 §4.1.2.1: once the client and redirect are validated, authorization errors go back through the redirect.
fn authorization_error(redirect_uri: &str, error: &str, state: Option<&str>) -> Response {
    let Ok(mut redirect) = reqwest::Url::parse(redirect_uri) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    {
        let mut query = redirect.query_pairs_mut();
        query.append_pair("error", error);
        if let Some(state) = state {
            query.append_pair("state", state);
        }
    }
    let mut response = StatusCode::FOUND.into_response();
    if let Ok(value) = HeaderValue::from_str(redirect.as_str()) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn authorize(
    State(oauth): State<Arc<OAuth>>,
    Query(query): Query<AuthorizeQuery>,
) -> Result<Response, ApiError> {
    oauth.binding(&query.client_id, &query.redirect_uri).await?;
    if query.response_type != "code" {
        return Ok(authorization_error(
            &query.redirect_uri,
            "unsupported_response_type",
            query.state.as_deref(),
        ));
    }
    if query.code_challenge_method != "S256" {
        return Ok(authorization_error(
            &query.redirect_uri,
            "invalid_request",
            query.state.as_deref(),
        ));
    }
    let mut headers = super::super::auth::credential_response_headers();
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
    Ok((headers, Html(include_str!("oauth.html"))).into_response())
}

async fn script() -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("oauth.js"),
    )
}

#[derive(serde::Deserialize)]
struct Approval {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    /// The user the page signed in as; a cookie replaced by another sign-in must not approve this code.
    user_id: uuid::Uuid,
}

async fn approve(
    State(oauth): State<Arc<OAuth>>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    require_same_origin(&headers)?;
    let binding = oauth.binding(&body.client_id, &body.redirect_uri).await?;
    let cookie = web_session_cookie(&headers).ok_or(YorishiroError::Unauthenticated)?;
    let actor = RequestAuth::new(&oauth.ctx)
        .resolve(&cookie, &header_pairs(&headers)?)
        .await?;
    if actor.user_id != Some(body.user_id) {
        return Err(YorishiroError::Unauthenticated.into());
    }
    let code =
        Entity::approve_browser_code(&oauth.ctx.db, &actor, &body.code_challenge, Some(&binding))
            .await?;
    let mut redirect =
        reqwest::Url::parse(&body.redirect_uri).map_err(|_| YorishiroError::Unauthenticated)?;
    {
        let mut query = redirect.query_pairs_mut();
        query.append_pair("code", &code);
        if let Some(state) = body.state.as_deref() {
            query.append_pair("state", state);
        }
    }
    Ok((
        super::super::auth::credential_response_headers(),
        Json(json!({ "redirect": redirect.as_str() })),
    ))
}

#[derive(serde::Deserialize)]
struct TokenRequest {
    grant_type: String,
    code: String,
    code_verifier: String,
    client_id: String,
    redirect_uri: String,
}

async fn token(State(oauth): State<Arc<OAuth>>, Form(body): Form<TokenRequest>) -> Response {
    if body.grant_type != "authorization_code" {
        return (
            StatusCode::BAD_REQUEST,
            super::super::auth::credential_response_headers(),
            Json(json!({ "error": "unsupported_grant_type" })),
        )
            .into_response();
    }
    let result = async {
        let binding = oauth.binding(&body.client_id, &body.redirect_uri).await?;
        Entity::redeem_browser_code(
            &oauth.ctx.db,
            &body.code,
            &body.code_verifier,
            Some(&binding),
        )
        .await
    }
    .await;
    match result {
        Ok(session) => (
            super::super::auth::credential_response_headers(),
            Json(json!({
                "access_token": session.plaintext,
                "token_type": "Bearer",
                "expires_in": CLIENT_SESSION_SECONDS,
            })),
        )
            .into_response(),
        Err(YorishiroError::Internal(error)) => {
            ApiError(YorishiroError::Internal(error)).into_response()
        }
        Err(_) => (
            StatusCode::BAD_REQUEST,
            super::super::auth::credential_response_headers(),
            Json(json!({ "error": "invalid_grant" })),
        )
            .into_response(),
    }
}
