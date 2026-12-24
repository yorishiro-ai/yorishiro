//! OAuth authorization-code flow with PKCE for MCP and REST clients.
//!
//! Both use browser approval and issue a short-lived access token bound to the intended interface.

use std::sync::Arc;

use axum::extract::{Form, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use loco_rs::app::AppContext;
use serde_json::json;

use crate::controllers::ApiError;
use crate::controllers::middleware::access_log::{self, oauth_check};
use crate::controllers::middleware::auth::{
    RequestAuth, approve_caller, header_pairs, web_session_actor,
};
use crate::data::settings::{McpClientNote, McpOAuth};
use crate::error::YorishiroError;
use crate::models::access_keys::{Entity, OAuthAudience, PresentedCredential};
use crate::models::mcp_oauth_clients;

mod approval_link;
mod iam_callbacks;
mod registration;

/// Marks a REST request issued by an MCP tool, which may carry an MCP-only session.
#[derive(Clone)]
pub(crate) struct McpRestRequest;

pub(super) struct OAuth {
    ctx: AppContext,
    origin: String,
    resources: Vec<String>,
    explicit: bool,
    clients: Vec<McpClientNote>,
}

impl OAuth {
    pub(super) fn new(ctx: AppContext, settings: &McpOAuth) -> Result<Self, String> {
        let origin = reqwest::Url::parse(&settings.origin).map_err(|e| e.to_string())?;
        if !matches!(origin.scheme(), "https" | "http")
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err("settings.mcp.oauth.origin must be an origin".into());
        }
        for note in &settings.clients {
            if !registration::valid_redirect(&note.url) {
                return Err("client callback URLs must be HTTPS or loopback".into());
            }
        }
        let mut resources = settings.resources.clone();
        if resources.is_empty() {
            resources.push(format!("{}/mcp", origin.origin().ascii_serialization()));
        }
        let mut hosts = std::collections::HashSet::new();
        for value in &resources {
            let url = reqwest::Url::parse(value).map_err(|e| e.to_string())?;
            if !matches!(url.scheme(), "http" | "https")
                || *value != format!("{}/mcp", url.origin().ascii_serialization())
                || !hosts.insert(url.authority().to_owned())
            {
                return Err(
                    "MCP resources require canonical HTTP(S) /mcp URLs with distinct authorities"
                        .into(),
                );
            }
        }
        Ok(Self {
            resources,
            explicit: !settings.resources.is_empty(),
            ctx,
            origin: origin.origin().ascii_serialization(),
            clients: settings.clients.clone(),
        })
    }

    pub(super) fn mount(self, router: Router, transport: Router) -> Router {
        let state = Arc::new(self);
        let oauth = Router::new()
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
            .nest("/auth/mcp", grant_routes(OAuthAudience::Mcp))
            .route("/auth/mcp/approval-link", post(approval_link::issue))
            .route("/auth/mcp/approve-link", post(approval_link::approve))
            .nest("/auth/rest", grant_routes(OAuthAudience::Rest))
            .route("/auth/mcp/register", post(registration::register))
            .route("/auth/rest/register", post(registration::register));
        let oauth = oauth.with_state(Arc::clone(&state));
        // With OAuth on, a request that names neither a credential nor a session is challenged so a client can discover how to sign in.
        // An expired or invalid MCP session is challenged here too: a JSON-RPC error inside a 200 would not start the client's reauthorization.
        let app = state.ctx.clone();
        let transport = transport.layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let oauth = Arc::clone(&state);
                let app = app.clone();
                async move {
                    let headers = request.headers();
                    let Some(target) = oauth.target(headers,request.uri()) else { return StatusCode::BAD_REQUEST.into_response(); };
                    let challenge = format!("Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",target.trim_end_matches("/mcp"));
                    let token = match crate::controllers::middleware::auth::extract_credential(headers) {
                        Some(PresentedCredential::Bearer(value)) if value.starts_with("YSIA") || value.starts_with("YSMC") => Some(value.to_owned()),
                        _ => None,
                    };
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
                                &PresentedCredential::Bearer(&token)
                                    .for_mcp(),
                                crate::controllers::middleware::auth::PresentedRequest::from_headers(
                                    &pairs,
                                ),
                            )
                            .await;
                        // Only an unusable credential starts reauthorization; the tool layer reports header and internal errors.
                        if let Ok(actor) = &outcome {
                            match Entity::check_resource(&app.db, actor.access_key_id, Some(target)).await {
                                Ok(()) => (),
                                Err(YorishiroError::Unauthenticated) => return challenge_response(&challenge),
                                Err(error) => return ApiError(error).into_response(),
                            }
                        } else if matches!(outcome, Err(YorishiroError::Unauthenticated)) {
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

    async fn client_exists(&self, client_id: &str) -> Result<bool, YorishiroError> {
        mcp_oauth_clients::Model::exists(&self.ctx.db, client_id).await
    }

    /// An empty list allows every host; otherwise the redirect's host must be one of the listed ones.
    fn allows_host(&self, redirect_uri: &str) -> bool {
        if self.clients.is_empty() {
            return true;
        }
        let host_of = |raw: &str| {
            reqwest::Url::parse(raw)
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
        };
        let Some(host) = host_of(redirect_uri) else {
            return false;
        };
        self.clients
            .iter()
            .any(|note| host_of(&note.url).as_deref() == Some(host.as_str()))
    }

    fn target(&self, headers: &HeaderMap, uri: &axum::http::Uri) -> Option<&str> {
        if !self.explicit {
            return Some(&self.resources[0]);
        }
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .or_else(|| uri.authority().map(axum::http::uri::Authority::as_str))?;
        self.resources.iter().map(String::as_str).find(|url| {
            url.split('/')
                .nth(2)
                .is_some_and(|authority| authority.eq_ignore_ascii_case(host))
        })
    }

    fn allows_resource(&self, audience: OAuthAudience, resource: Option<&str>) -> bool {
        resource.is_none_or(|value| match audience {
            OAuthAudience::Mcp => self.resources.iter().any(|url| url == value),
            OAuthAudience::Rest => reqwest::Url::parse(value).is_ok_and(|url| {
                url.fragment().is_none() && url.origin().ascii_serialization() == self.origin
            }),
        })
    }

    fn target_binding(
        &self,
        mut binding: String,
        audience: OAuthAudience,
        resource: Option<&str>,
    ) -> String {
        if matches!(audience, OAuthAudience::Mcp) {
            binding.push('\n');
            binding.push_str(resource.unwrap_or(&self.resources[0]));
        }
        binding
    }

    async fn binding(
        &self,
        client_id: &str,
        redirect_uri: &str,
        audience: OAuthAudience,
    ) -> Result<String, YorishiroError> {
        // A client's redirect is matched exactly against its registration.
        use mcp_oauth_clients::RedirectCheck;
        oauth_check(
            "client_id_kind",
            if client_id.starts_with("YKIA") {
                "iam"
            } else if uuid::Uuid::parse_str(client_id).is_ok() {
                "uuid"
            } else {
                "other"
            },
        );
        if client_id.starts_with("YKIA") {
            if !matches!(audience, OAuthAudience::Mcp)
                || !self.allows_host(redirect_uri)
                || !registration::valid_redirect(redirect_uri)
                || !iam_callbacks::allows(redirect_uri, &self.clients)
            {
                oauth_check("redirect_check", "uri_mismatch");
                return Err(YorishiroError::Unauthenticated);
            }
            let key = Entity::oauth_client(&self.ctx.db, client_id).await?;
            return Ok(format!("iam:{}\n{redirect_uri}", key.access_key_id));
        }
        let check =
            mcp_oauth_clients::Model::check_redirect(&self.ctx.db, client_id, redirect_uri).await?;
        let allowed = self.allows_host(redirect_uri);
        oauth_check(
            "redirect_check",
            match check {
                RedirectCheck::UnknownClient => "unknown_client",
                RedirectCheck::Mismatch => "uri_mismatch",
                RedirectCheck::Matched => "matched",
            },
        );
        oauth_check("callback_host", if allowed { "allowed" } else { "denied" });
        if check != RedirectCheck::Matched || !allowed {
            return Err(YorishiroError::Unauthenticated);
        }
        Ok(format!("{client_id}\n{redirect_uri}"))
    }
}

fn grant_routes(audience: OAuthAudience) -> Router<Arc<OAuth>> {
    Router::new()
        .route("/authorize", get(authorize))
        .route("/authorize.js", get(script))
        .route("/session", get(approval_session))
        .route("/approve", post(approve))
        .route("/token", post(token))
        .layer(Extension(audience))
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

async fn protected_resource(
    State(oauth): State<Arc<OAuth>>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let Some(target) = oauth.target(&headers, &uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    Json(json!({
        "resource": target,
        "authorization_servers": [oauth.origin],
        "bearer_methods_supported": ["header"],
    }))
    .into_response()
}

async fn authorization_server(State(oauth): State<Arc<OAuth>>) -> Json<serde_json::Value> {
    let metadata = json!({
        "issuer": oauth.origin,
        "authorization_endpoint": format!("{}/auth/mcp/authorize", oauth.origin),
        "token_endpoint": format!("{}/auth/mcp/token", oauth.origin),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token", "client_credentials"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_post", "client_secret_basic"],
        "registration_endpoint": format!("{}/auth/mcp/register", oauth.origin),
    });
    Json(metadata)
}

#[derive(serde::Deserialize)]
struct AuthorizeQuery {
    response_type: String,
    client_id: String,
    redirect_uri: String,
    code_challenge_method: String,
    state: Option<String>,
    resource: Option<String>,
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
    Extension(audience): Extension<OAuthAudience>,
    Query(query): Query<AuthorizeQuery>,
) -> Result<Response, ApiError> {
    oauth
        .binding(&query.client_id, &query.redirect_uri, audience)
        .await?;
    if !oauth.allows_resource(audience, query.resource.as_deref()) {
        return Ok(authorization_error(
            &query.redirect_uri,
            "invalid_target",
            query.state.as_deref(),
        ));
    }
    if query.response_type != "code" {
        oauth_check("authorization_error", "unsupported_response_type");
        return Ok(authorization_error(
            &query.redirect_uri,
            "unsupported_response_type",
            query.state.as_deref(),
        ));
    }
    if query.code_challenge_method != "S256" {
        oauth_check("authorization_error", "invalid_challenge_method");
        return Ok(authorization_error(
            &query.redirect_uri,
            "invalid_request",
            query.state.as_deref(),
        ));
    }
    Ok((
        super::super::auth::sign_in_page_headers(),
        Html(include_str!("oauth.html")),
    )
        .into_response())
}

async fn script() -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("oauth.js"),
    )
}

#[derive(serde::Serialize)]
struct ApprovalSession {
    authenticated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<uuid::Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    yrn: Option<String>,
    tenant_root: bool,
}

fn unauthenticated_session() -> (HeaderMap, Json<ApprovalSession>) {
    (
        super::super::auth::credential_response_headers(),
        Json(ApprovalSession {
            authenticated: false,
            user_id: None,
            yrn: None,
            tenant_root: false,
        }),
    )
}

async fn approval_session(
    State(oauth): State<Arc<OAuth>>,
    headers: HeaderMap,
) -> Result<(HeaderMap, Json<ApprovalSession>), ApiError> {
    let actor = match web_session_actor(&oauth.ctx, &headers).await {
        Ok(Some(actor)) => actor,
        Ok(None) | Err(YorishiroError::ValidationFailed { .. }) => {
            return Ok(unauthenticated_session());
        }
        Err(error) => return Err(error.into()),
    };
    let identity = match crate::models::iam::access::identity(&oauth.ctx.db, &actor).await {
        Ok(identity) => identity,
        Err(YorishiroError::Unauthenticated) => return Ok(unauthenticated_session()),
        Err(error) => return Err(error.into()),
    };
    Ok((
        super::super::auth::credential_response_headers(),
        Json(ApprovalSession {
            authenticated: true,
            user_id: identity.current.user_id,
            yrn: Some(identity.yrn),
            tenant_root: identity.tenant_root,
        }),
    ))
}

#[derive(serde::Deserialize)]
struct Approval {
    resource: Option<String>,
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    state: Option<String>,
    /// The user the page signed in as; a cookie replaced by another sign-in must not approve this code.
    user_id: uuid::Uuid,
}

async fn approve(
    State(oauth): State<Arc<OAuth>>,
    Extension(audience): Extension<OAuthAudience>,
    headers: HeaderMap,
    Json(body): Json<Approval>,
) -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    if !oauth.allows_resource(audience, body.resource.as_deref()) {
        return Err(YorishiroError::Unauthenticated.into());
    }
    let binding = oauth
        .binding(&body.client_id, &body.redirect_uri, audience)
        .await?;
    let binding = oauth.target_binding(binding, audience, body.resource.as_deref());
    let actor = approve_caller(&oauth.ctx, &headers, body.user_id).await?;
    let code = Entity::approve_browser_code(
        &oauth.ctx.db,
        &actor,
        &body.code_challenge,
        Some((&binding, audience)),
    )
    .await?;
    approval_response(&body.redirect_uri, body.state.as_deref(), &code)
}

fn approval_response(
    redirect_uri: &str,
    state: Option<&str>,
    code: &str,
) -> Result<(HeaderMap, Json<serde_json::Value>), ApiError> {
    let mut redirect =
        reqwest::Url::parse(redirect_uri).map_err(|_| YorishiroError::Unauthenticated)?;
    {
        let mut query = redirect.query_pairs_mut();
        query.append_pair("code", code);
        if let Some(state) = state {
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
    code: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
    client_id: Option<String>,
    client_secret: Option<String>,
    duration_seconds: Option<u32>,
    scope: Option<String>,
    resource: Option<String>,
    redirect_uri: Option<String>,
}

fn token_response(access: &str, refresh: Option<&str>, expires_in: u32) -> Response {
    (
        super::super::auth::credential_response_headers(),
        Json(json!({
            "access_token": access,
            "token_type": "Bearer",
            "expires_in": expires_in,
            "refresh_token": refresh,
        })),
    )
        .into_response()
}

async fn browser_client(
    oauth: &OAuth,
    audience: OAuthAudience,
    headers: &HeaderMap,
    body: &mut TokenRequest,
) -> Result<Option<String>, Response> {
    let iam = body
        .client_id
        .as_deref()
        .is_some_and(|id| id.starts_with("YKIA"))
        || headers.contains_key(header::AUTHORIZATION)
        || body.client_secret.is_some();
    if !iam {
        return Ok(None);
    }
    if !matches!(audience, OAuthAudience::Mcp) {
        return Err(token_error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
        ));
    }
    let credential = match super::super::auth::token_credential(
        headers,
        body.client_id.take(),
        body.client_secret.take(),
    ) {
        Ok(value) => value,
        Err((status, error)) => return Err(token_error_response(status, error)),
    };
    let PresentedCredential::Basic(pair) = &credential else {
        return Err(token_error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
        ));
    };
    let Some((id, _)) = pair
        .split_once(':')
        .filter(|(id, _)| id.starts_with("YKIA"))
    else {
        return Err(token_error_response(
            StatusCode::UNAUTHORIZED,
            "invalid_client",
        ));
    };
    oauth_check(
        "authentication",
        if headers.contains_key(header::AUTHORIZATION) {
            "client_secret_basic"
        } else {
            "client_secret_post"
        },
    );
    let actor = match RequestAuth::new(&oauth.ctx)
        .authenticate(&credential, &[])
        .await
    {
        Ok(actor) => actor,
        Err(error) => return Err(token_failure(&error)),
    };
    body.client_id = Some(id.to_owned());
    Ok(Some(format!("iam:{}", actor.access_key_id)))
}

async fn token(
    State(oauth): State<Arc<OAuth>>,
    Extension(audience): Extension<OAuthAudience>,
    headers: HeaderMap,
    Form(mut body): Form<TokenRequest>,
) -> Response {
    if !oauth.allows_resource(audience, body.resource.as_deref()) {
        return token_error_response(StatusCode::BAD_REQUEST, "invalid_target");
    }
    if body.grant_type == "client_credentials" {
        oauth_check("grant", "client_credentials");
        return exchange_client_credentials(&oauth, &headers, &body, audience).await;
    }
    let client = match browser_client(&oauth, audience, &headers, &mut body).await {
        Ok(client) => client,
        Err(response) => return response,
    };
    let result = match body.grant_type.as_str() {
        "authorization_code" => {
            oauth_check("grant", "authorization_code");
            async {
                let (Some(code), Some(verifier), Some(redirect), Some(client_id)) = (
                    body.code.as_deref(),
                    body.code_verifier.as_deref(),
                    body.redirect_uri.as_deref(),
                    body.client_id.as_deref(),
                ) else {
                    return Err(YorishiroError::Unauthenticated);
                };
                let binding = oauth.binding(client_id, redirect, audience).await?;
                if client
                    .as_ref()
                    .is_some_and(|id| !binding.starts_with(&format!("{id}\n")))
                {
                    return Err(YorishiroError::Unauthenticated);
                }
                let binding = oauth.target_binding(binding, audience, body.resource.as_deref());
                let (session, refresh, seconds) = Entity::redeem_browser_code(
                    &oauth.ctx.db,
                    code,
                    verifier,
                    Some((&binding, audience)),
                )
                .await?;
                Ok((session.plaintext, refresh, seconds))
            }
            .await
        }
        "refresh_token" => {
            oauth_check("grant", "refresh_token");
            async {
                let (Some(token), Some(client_id)) =
                    (body.refresh_token.as_deref(), body.client_id.as_deref())
                else {
                    return Err(YorishiroError::Unauthenticated);
                };
                if client.is_none() && !oauth.client_exists(client_id).await? {
                    return Err(YorishiroError::Unauthenticated);
                }
                let client_id = client.as_deref().unwrap_or(client_id);
                let (session, next, seconds) = Entity::refresh_oauth_session(
                    &oauth.ctx.db,
                    token,
                    client_id,
                    audience,
                    body.redirect_uri.as_deref(),
                    body.resource
                        .as_deref()
                        .filter(|_| matches!(audience, OAuthAudience::Mcp)),
                    &oauth.resources,
                )
                .await?;
                Ok((session.plaintext, Some(next), seconds))
            }
            .await
        }
        _ => {
            oauth_check("grant", "unsupported");
            return (
                StatusCode::BAD_REQUEST,
                super::super::auth::credential_response_headers(),
                Json(json!({ "error": "unsupported_grant_type" })),
            )
                .into_response();
        }
    };
    match result {
        Ok((access, refresh, seconds)) => token_response(&access, refresh.as_deref(), seconds),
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

/// Exchanges an IAM access key for a temporary session, the machine-to-machine grant.
///
/// The key names its tenant and principal, so the request carries no tenant. The session keeps
/// exactly the key's IAM permissions.
async fn exchange_client_credentials(
    oauth: &OAuth,
    headers: &HeaderMap,
    body: &TokenRequest,
    audience: OAuthAudience,
) -> Response {
    if body.scope.as_deref().is_some_and(|scope| !scope.is_empty()) {
        return token_error_response(StatusCode::BAD_REQUEST, "invalid_scope");
    }
    let credential = match super::super::auth::token_credential(
        headers,
        body.client_id.clone(),
        body.client_secret.clone(),
    ) {
        Ok(credential) => credential,
        Err((status, error)) => return token_error_response(status, error),
    };
    let caller = match RequestAuth::new(&oauth.ctx)
        .authenticate(&credential, &[])
        .await
    {
        Ok(caller) => caller,
        Err(error) => return token_failure(&error),
    };
    match Entity::exchange_long_term_key(
        &oauth.ctx.db,
        &caller,
        body.duration_seconds,
        matches!(audience, OAuthAudience::Mcp)
            .then(|| body.resource.as_deref().unwrap_or(&oauth.resources[0])),
    )
    .await
    {
        Ok((key, seconds)) => token_response(&key.plaintext, None, seconds),
        Err(error) => token_failure(&error),
    }
}

/// Maps a failed exchange the way `/auth/token` does, keeping the token response envelope.
fn token_failure(error: &YorishiroError) -> Response {
    access_log::failed(error);
    match error {
        YorishiroError::ValidationFailed { .. } => {
            token_error_response(StatusCode::BAD_REQUEST, "invalid_request")
        }
        YorishiroError::Internal(_) => {
            token_error_response(StatusCode::INTERNAL_SERVER_ERROR, "server_error")
        }
        _ => token_error_response(StatusCode::UNAUTHORIZED, "invalid_client"),
    }
}

fn token_error_response(status: StatusCode, error: &'static str) -> Response {
    let mut headers = super::super::auth::credential_response_headers();
    if status == StatusCode::UNAUTHORIZED {
        headers.insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Yorishiro\""),
        );
    }
    (status, headers, Json(json!({ "error": error }))).into_response()
}
