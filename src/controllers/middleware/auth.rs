//! The authentication guard every entry point (REST, MCP) resolves a request through.
//!
//! Persistence of keys lives on `models::access_keys`; this module turns a presented credential into an [`AuthContext`] for one tenant and, when selected, one workspace.
//! A new authenticated entry point goes through [`RequestAuth`] rather than calling `Entity::authenticate_for_app` directly.

use axum::http::HeaderMap;
use axum::http::header;
use base64::{Engine, engine::general_purpose::STANDARD};
use loco_rs::app::AppContext;

use crate::error::YorishiroError;
use crate::models::access_keys::{AuthContext, Entity, PresentedCredential, WORKSPACE_HEADER};
use uuid::Uuid;

pub(crate) const WEB_SESSION_COOKIE: &str = "__Host-yorishiro-session";

pub(crate) fn require_same_origin(headers: &HeaderMap) -> Result<(), YorishiroError> {
    let denied = || YorishiroError::AccessDenied {
        message: "browser sessions require a same-origin request".into(),
        hint: "open the Web UI on the same HTTPS origin as the API".into(),
    };
    // Browsers send Origin on cross-origin requests and on same-origin non-GET requests;
    // when it is present it must name the Host the request was sent to (OWASP CSRF defense in depth).
    if let Some(origin) = headers.get(header::ORIGIN) {
        let authority = origin
            .to_str()
            .ok()
            .and_then(|origin| origin.split_once("://"))
            .map(|(_, authority)| authority.trim_end_matches('/'));
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok());
        if authority.is_none() || authority != host {
            return Err(denied());
        }
    }
    let mut site = headers.get_all("sec-fetch-site").iter();
    if site.next().is_some_and(|value| value == "same-origin") && site.next().is_none() {
        return Ok(());
    }
    Err(denied())
}

pub(crate) fn web_session_cookie(headers: &HeaderMap) -> Option<PresentedCredential<'_>> {
    let mut sessions = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|item| item.trim().split_once('='))
        .filter_map(|(name, secret)| (name == WEB_SESSION_COOKIE).then_some(secret));
    let secret = sessions.next()?;
    if secret.is_empty() || sessions.next().is_some() {
        return None;
    }
    Some(PresentedCredential::Bearer(secret))
}

pub(crate) fn header_pairs(headers: &HeaderMap) -> Result<Vec<(String, String)>, YorishiroError> {
    let mut pairs = Vec::new();
    for (name, value) in headers {
        if name == header::COOKIE {
            continue;
        }
        match value.to_str() {
            Ok(value) => pairs.push((name.as_str().to_owned(), value.to_owned())),
            Err(_) if name == "x-tenant-id" || name == WORKSPACE_HEADER => {
                return Err(YorishiroError::invalid_input(
                    format!("{name} is not a valid UUID"),
                    "send a UUID or omit the header",
                ));
            }
            Err(_) => {}
        }
    }
    Ok(pairs)
}

/// Resolves an optional browser session without issuing an authentication challenge.
pub(crate) async fn web_session_actor(
    app: &AppContext,
    headers: &HeaderMap,
) -> Result<Option<AuthContext>, YorishiroError> {
    require_same_origin(headers)?;
    let Some(cookie) = web_session_cookie(headers) else {
        return Ok(None);
    };
    match RequestAuth::new(app)
        .resolve(&cookie, &header_pairs(headers)?)
        .await
    {
        Ok(actor) => Ok(Some(actor)),
        Err(YorishiroError::Unauthenticated) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Resolves the caller of a browser approval: same origin, a web session cookie, and the user the page claims.
pub(crate) async fn approve_caller(
    app: &AppContext,
    headers: &HeaderMap,
    user_id: Uuid,
) -> Result<AuthContext, YorishiroError> {
    let actor = web_session_actor(app, headers)
        .await?
        .ok_or(YorishiroError::Unauthenticated)?;
    if actor.user_id != Some(user_id) {
        return Err(YorishiroError::Unauthenticated);
    }
    Ok(actor)
}

pub(crate) fn extract_credential(headers: &HeaderMap) -> Option<PresentedCredential<'_>> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let full = value;
    let (scheme, value) = value.split_once(' ')?;
    if scheme == "AWS4-HMAC-SHA256" {
        return Some(PresentedCredential::SigV4(full));
    }
    if scheme.eq_ignore_ascii_case("bearer") {
        return (!value.is_empty()).then_some(PresentedCredential::Bearer(value));
    }
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(STANDARD.decode(value).ok()?).ok()?;
    let (id, secret) = decoded.split_once(':')?;
    if id.is_empty() || secret.is_empty() || !decoded.bytes().all(|byte| byte.is_ascii_graphic()) {
        return None;
    }
    Some(PresentedCredential::Basic(decoded))
}

/// What a credential check can see of the request beyond the key itself.
///
/// A caller without an HTTP request in hand passes no method or URI, and a credential that needs them (a signed request) is then rejected.
#[derive(Clone, Copy)]
pub(crate) struct PresentedRequest<'a> {
    pub(crate) method: Option<&'a axum::http::Method>,
    pub(crate) uri: Option<&'a axum::http::Uri>,
    pub(crate) headers: &'a [(String, String)],
}

impl<'a> PresentedRequest<'a> {
    pub(crate) const fn from_headers(headers: &'a [(String, String)]) -> Self {
        Self {
            method: None,
            uri: None,
            headers,
        }
    }
}

/// A present but unparseable value is a validation error, never "not sent": treating it as absent would send a request meant for one workspace to another.
fn requested_workspace(headers: &[(String, String)]) -> Result<Option<Uuid>, YorishiroError> {
    let mut requested = None;
    for (_, value) in headers.iter().filter(|(name, _)| name == WORKSPACE_HEADER) {
        let workspace = Uuid::parse_str(value.trim()).map_err(|_| {
            YorishiroError::invalid_input(
                format!("{WORKSPACE_HEADER} is not a valid UUID"),
                "send one workspace UUID or omit the header",
            )
        })?;
        if requested.is_some_and(|previous| previous != workspace) {
            return Err(YorishiroError::invalid_input(
                format!("conflicting {WORKSPACE_HEADER} values"),
                "send one workspace UUID",
            ));
        }
        requested = Some(workspace);
    }
    Ok(requested)
}

/// Authentication resolves the workspace from the request, or from the tenant's only workspace.
/// When neither applies, each operation decides whether to span workspaces or ask for a selection.
///
/// The returned context's `tenant_id` owns its `workspace_id`, since the RLS session variables are set from both.
async fn verify(
    app: &AppContext,
    presented_key: &PresentedCredential<'_>,
    request: PresentedRequest<'_>,
) -> Result<AuthContext, YorishiroError> {
    let requested = requested_workspace(request.headers)?;
    if let PresentedCredential::SigV4(header) = presented_key {
        let (Some(method), Some(uri)) = (request.method, request.uri) else {
            return Err(YorishiroError::Unauthenticated);
        };
        return Entity::authenticate_signed(app, header, method, uri, request.headers, requested)
            .await;
    }
    Entity::authenticate_for_app(app, presented_key, requested).await
}

pub(crate) struct RequestAuth<'a> {
    app: &'a AppContext,
}

impl<'a> RequestAuth<'a> {
    pub(crate) const fn new(app: &'a AppContext) -> Self {
        Self { app }
    }

    pub(crate) async fn resolve(
        &self,
        key: &PresentedCredential<'_>,
        headers: &[(String, String)],
    ) -> Result<AuthContext, YorishiroError> {
        self.resolve_request(key, PresentedRequest::from_headers(headers))
            .await
    }

    /// Resolves a credential for a request whose method and URI are known, which a signature check needs.
    pub(crate) async fn resolve_request(
        &self,
        key: &PresentedCredential<'_>,
        request: PresentedRequest<'_>,
    ) -> Result<AuthContext, YorishiroError> {
        let headers = request.headers;
        let ctx = verify(self.app, key, request).await?;
        for (_, value) in headers.iter().filter(|(name, _)| name == "x-tenant-id") {
            let tenant_id = Uuid::parse_str(value.trim()).map_err(|_| {
                YorishiroError::invalid_input(
                    "x-tenant-id is not a valid UUID",
                    "send the tenant's UUID or omit the header",
                )
            })?;
            if tenant_id != ctx.tenant_id {
                return Err(YorishiroError::Unauthenticated);
            }
        }
        super::access_log::authenticated(&ctx).await?;
        Ok(ctx)
    }

    pub(crate) async fn authenticate(
        &self,
        key: &PresentedCredential<'_>,
        headers: &[(String, String)],
    ) -> Result<AuthContext, YorishiroError> {
        self.authenticate_request(key, PresentedRequest::from_headers(headers))
            .await
    }

    pub(crate) async fn authenticate_request(
        &self,
        key: &PresentedCredential<'_>,
        request: PresentedRequest<'_>,
    ) -> Result<AuthContext, YorishiroError> {
        let ctx = self.resolve_request(key, request).await?;
        Entity::touch_authenticated(self.app, &ctx).await?;
        Ok(ctx)
    }
}
