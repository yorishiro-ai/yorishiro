use std::{cell::RefCell, sync::Arc, time::Instant};

use axum::{
    extract::{MatchedPath, Query, Request},
    middleware::Next,
    response::{IntoResponse, Response},
};
use loco_rs::{
    app::AppContext,
    controller::middleware::request_id::{LocoRequestId, request_id_middleware},
};
use tracing::Instrument;

use sea_orm::DatabaseConnection;
use uuid::Uuid;

use crate::models::access_keys::{AuthContext, PresentedCredential};
use crate::models::api_events;
use crate::models::iam::policy::{Action, Resource};

#[derive(Default)]
struct Operation {
    /// Where the `started` row of a write goes, until it has been written.
    pending: Option<(DatabaseConnection, api_events::Call)>,
    request_id: String,
    caller: Option<AuthContext>,
    /// The tenant a call belongs to before (or without) an authenticated caller, such as an OIDC exchange.
    tenant_id: Option<Uuid>,
    invoked_by: Option<String>,
    permissions: Vec<(Action, Resource)>,
    /// Resources the call accessed or changed, noted by the model.
    resources: Vec<serde_json::Value>,
    /// The session the call issued, kept until the call succeeds so a rolled-back key is not named.
    issued_session: Option<serde_json::Value>,
    /// The code, fixed description and HTTP status of the error the call ended with.
    error: Option<(String, String, u16)>,
    denied: bool,
}

tokio::task_local! {
    static OPERATION: RefCell<Operation>;
}

#[derive(Clone)]
struct AuditRequestId(String);

pub(crate) fn request_id(extensions: &axum::http::Extensions) -> Option<&str> {
    extensions
        .get::<LocoRequestId>()
        .map(LocoRequestId::get)
        .or_else(|| extensions.get::<AuditRequestId>().map(|id| id.0.as_str()))
}

/// # Errors
/// Returns an error when the write cannot be attributed in the trail, so the call is refused.
pub(crate) async fn authenticated(actor: &AuthContext) -> Result<(), crate::YorishiroError> {
    let pending = OPERATION
        .try_with(|operation| {
            let mut operation = operation.borrow_mut();
            operation.caller = Some(actor.clone());
            operation.pending.take()
        })
        .ok()
        .flatten();
    if let Some((db, event)) = pending {
        event.authenticated(&db, actor).await?;
    }
    Ok(())
}

/// Files a call with no authenticated caller in the trail of the tenant it was aimed at.
pub(crate) fn attributed(tenant: Result<Option<Uuid>, sea_orm::DbErr>) {
    match tenant {
        Ok(Some(tenant_id)) => {
            let _ =
                OPERATION.try_with(|operation| operation.borrow_mut().tenant_id = Some(tenant_id));
        }
        Ok(None) => {}
        Err(error) => tracing::warn!(%error, "the tenant of a call could not be resolved"),
    }
}

/// Files a refused credential in the trail of the tenant that issued its key, so the tenant can see it being tried.
pub(crate) async fn rejected_credential(
    db: &DatabaseConnection,
    credential: &PresentedCredential<'_>,
) {
    let key_id = match credential {
        PresentedCredential::Bearer(value) => {
            // A `ysr_` key's public id holds an underscore itself.
            let end = usize::from(value.starts_with("ysr_"));
            value
                .match_indices('_')
                .nth(end)
                .map(|(at, _)| &value[..at])
        }
        PresentedCredential::Basic(pair) => pair.split_once(':').map(|(id, _)| id),
        PresentedCredential::SigV4(header) => header
            .split_once("Credential=")
            .and_then(|(_, scope)| scope.split_once('/'))
            .map(|(id, _)| id),
    };
    // A tenant the handler already named wins over whatever else the request carried.
    let attributed_already = OPERATION
        .try_with(|operation| {
            let operation = operation.borrow();
            operation.caller.is_some() || operation.tenant_id.is_some()
        })
        .unwrap_or(true);
    if let Some(key_id) = key_id
        && !attributed_already
    {
        attributed(api_events::tenant_of_key_id(db, key_id).await);
    }
}

pub(crate) fn current_request_id() -> Option<String> {
    OPERATION
        .try_with(|operation| operation.borrow().request_id.clone())
        .ok()
        .filter(|id| !id.is_empty())
}

pub(crate) fn current_invoker() -> Option<String> {
    OPERATION
        .try_with(|operation| {
            let operation = operation.borrow();
            operation
                .caller
                .as_ref()
                .map(AuthContext::yrn)
                .or_else(|| operation.invoked_by.clone())
        })
        .ok()
        .flatten()
}

/// Runs background work under the request and caller that started it, so jobs it enqueues inherit both.
/// Returns what the work noted alongside its result.
pub(crate) async fn within_request<T>(
    request_id: String,
    invoked_by: Option<String>,
    work: impl Future<Output = T>,
) -> (T, Vec<serde_json::Value>) {
    OPERATION
        .scope(
            RefCell::new(Operation {
                request_id,
                invoked_by,
                ..Operation::default()
            }),
            async {
                let result = work.await;
                let notes = OPERATION
                    .with(|operation| std::mem::take(&mut operation.borrow_mut().resources));
                (result, notes)
            },
        )
        .await
}

pub(crate) fn failed(error: &crate::YorishiroError) {
    let _ = OPERATION.try_with(|operation| {
        operation.borrow_mut().error = Some((
            error.trail_code().to_owned(),
            error.trail_message(),
            error.trail_status(),
        ));
    });
}

pub(crate) fn authorized(action: Action, target: Resource) {
    let _ = OPERATION.try_with(|operation| {
        let mut operation = operation.borrow_mut();
        if !operation.permissions.contains(&(action, target)) {
            operation.permissions.push((action, target));
        }
    });
}

pub(crate) fn noted(action: Action, detail: &serde_json::Value) {
    let _ = OPERATION.try_with(|operation| {
        let note = serde_json::json!({"action": action.qualified(), "detail": detail});
        let mut operation = operation.borrow_mut();
        // A call without an authenticated caller belongs to the tenant it changed.
        if let Some(tenant_id) = detail["tenant_id"].as_str().and_then(|id| id.parse().ok()) {
            operation.tenant_id = Some(tenant_id);
        }
        if !operation.resources.contains(&note) {
            operation.resources.push(note);
        }
    });
}

/// Records the session a call issued, so the trail links a temporary key to the exchange that created it even after the key expires.
///
/// The note is kept until the call succeeds: a failed commit rolls the key back, and the trail must not name it.
pub(crate) fn noted_session(key: &crate::models::access_keys::Model) {
    let mut detail = serde_json::Map::new();
    detail.insert("access_key_id".into(), key.id.to_string().into());
    detail.insert("credential_kind".into(), key.kind.clone().into());
    for (name, value) in [
        ("user_id", key.user_id),
        ("session_issuer_key_id", key.session_issuer_key_id),
        ("role_id", key.role_id),
    ] {
        if let Some(value) = value {
            detail.insert(name.into(), value.to_string().into());
        }
    }
    if let Some(source) = &key.session_source {
        detail.insert("session_source".into(), source.clone().into());
    }
    let _ = OPERATION.try_with(|operation| {
        let mut operation = operation.borrow_mut();
        // A sign-in or code exchange has no authenticated caller, so the issued key names the tenant.
        operation.tenant_id = Some(key.tenant_id);
        operation.issued_session = Some(serde_json::json!({"detail": detail}));
    });
}

pub(crate) fn oauth_check(field: &'static str, value: &'static str) {
    let _ = OPERATION.try_with(|operation| {
        operation.borrow_mut().resources.push(serde_json::json!({
            "detail": { (field): value }
        }));
    });
}

pub(crate) fn denied() {
    let _ = OPERATION.try_with(|operation| operation.borrow_mut().denied = true);
}

pub(crate) struct Call<'a> {
    pub transport: api_events::TrailTransport,
    pub operation: &'a str,
    pub request_id: Option<&'a str>,
    pub read_only: bool,
    /// Whether the completed call is also written to the log.
    /// The durable trail records every call regardless, so turning request logging off never removes audit rows.
    pub trace: bool,
    pub source_ip: Option<std::net::IpAddr>,
    pub user_agent: &'a str,
    pub parameters: serde_json::Value,
}

/// These are POSTs only because they carry a body; MCP and IAM both classify them as reads.
pub(crate) fn is_read_only_post(path: &str) -> bool {
    let names_one = |prefix: &str, suffix: &str| {
        path.strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|id| !id.contains('/'))
    };
    path == "/api/simulate-principal-policy"
        || path == "/api/entities/batch-get"
        || path == "/api/search/across"
        || names_one("/api/workspaces/", "/inbox/observe")
        || names_one("/api/entities/", "/thinning")
}

/// Paths that change state while arriving as a read method, as declared with `Routes::add_write_on_read`.
///
/// Maintenance and the audit trail both read this one list, so a route cannot be a write for one and a read for the other.
#[derive(Clone)]
pub(crate) struct WritesOnRead(pub(crate) Arc<[String]>);

/// Whether a request only reads state.
///
/// MCP performs its own check at tool dispatch, where the operation is known, so the HTTP request itself counts as a read.
#[must_use]
pub fn request_is_read_only(method: &str, path: &str, writes_on_read: &[String]) -> bool {
    if path == "/mcp" {
        return true;
    }
    if writes_on_read
        .iter()
        .any(|write| route_matches(write, path))
    {
        return false;
    }
    matches!(method, "GET" | "HEAD" | "OPTIONS") || is_read_only_post(path)
}

/// Whether `path` is the declared route, whose last segment may be a `{parameter}`.
pub(crate) fn route_matches(route: &str, path: &str) -> bool {
    match route.rsplit_once('/') {
        Some((prefix, last)) if last.starts_with('{') => path
            .rsplit_once('/')
            .is_some_and(|(parent, segment)| parent == prefix && !segment.is_empty()),
        _ => route == path,
    }
}

pub(crate) fn source_ip(extensions: &axum::http::Extensions) -> Option<std::net::IpAddr> {
    super::client_network::client_ip(extensions)
}

pub(crate) fn user_agent(headers: &axum::http::HeaderMap) -> &str {
    headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

fn log_completed(
    event: &api_events::Call,
    request_id: &str,
    completion: &api_events::Completion,
    code: Option<i64>,
) {
    let caller = completion.caller.as_ref();
    tracing::info!(
        transport = event.transport.as_db_str(),
        operation = event.event_name,
        request_id,
        read_only = event.read_only,
        source_ip = event.source_ip,
        user_agent = event.user_agent,
        caller = caller
            .map(AuthContext::yrn)
            .as_deref()
            .unwrap_or("unauthenticated"),
        tenant_id = caller
            .map(|actor| actor.tenant_id)
            .or(completion.tenant_id)
            .map(tracing::field::display),
        user_id = caller
            .and_then(|actor| actor.user_id)
            .map(tracing::field::display),
        workspace = caller.and_then(AuthContext::workspace_yrn).as_deref(),
        outcome = completion.outcome.as_db_str(),
        code,
        permissions = ?completion.permissions,
        resources = ?completion.resources,
        latency_ms = completion.latency_ms,
        "request completed",
    );
}

/// A call with neither a caller nor a resolvable tenant is only logged.
/// A call that can change something is refused, before it runs for its caller, when its start cannot be recorded.
/// A read is refused, before its data is returned, when its completion cannot be recorded.
/// A write that already took effect keeps its response when only its completion is lost: the `started` row marks it and the error log names its request.
pub(crate) async fn track<T>(
    call: Call<'_>,
    db: &DatabaseConnection,
    run: impl Future<Output = T>,
    classify: impl FnOnce(&T) -> (api_events::TrailOutcome, Option<i64>),
    unavailable: impl FnOnce() -> T,
) -> T {
    // A request without the id layer still needs an id of its own, or the trail cannot correlate what one request did.
    let request_id = call
        .request_id
        .map_or_else(|| crate::db::new_id().to_string(), str::to_owned);
    let trace = call.trace;
    let event = api_events::Call {
        request_id: request_id.clone(),
        transport: call.transport,
        event_name: call.operation.to_owned(),
        read_only: call.read_only,
        source_ip: call.source_ip.map(|address| address.to_string()),
        user_agent: call.user_agent.to_owned(),
        parameters: call.parameters,
    };
    let span = tracing::error_span!(
        "request",
        transport = call.transport.as_db_str(),
        operation = call.operation,
        request_id
    );
    let started = Instant::now();
    let operation = Operation {
        request_id: request_id.clone(),
        pending: (!event.read_only).then(|| (db.clone(), event.clone())),
        ..Operation::default()
    };
    OPERATION
        .scope(
            RefCell::new(operation),
            async move {
                let response = run.await;
                let (outcome, code) = classify(&response);
                let record = OPERATION.with(RefCell::take);
                let permissions: Vec<String> = record
                    .permissions
                    .iter()
                    .map(|(action, target)| format!("{} {}", action.qualified(), target.yrn()))
                    .collect();
                let mut resources = record.resources;
                if outcome == api_events::TrailOutcome::Success
                    && let Some(issued) = record.issued_session
                {
                    resources.push(issued);
                }
                let completion = api_events::Completion {
                    permissions,
                    outcome: if record.denied && outcome != api_events::TrailOutcome::Success {
                        api_events::TrailOutcome::Denied
                    } else {
                        outcome
                    },
                    status_code: code
                        .or_else(|| record.error.as_ref().map(|error| i64::from(error.2))),
                    error_code: record.error.as_ref().map(|error| error.0.clone()),
                    error_message: record.error.as_ref().map(|error| error.1.clone()),
                    latency_ms: i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
                    caller: record.caller,
                    tenant_id: record.tenant_id,
                    resources,
                };
                // A call nobody's trail can show goes to the log only, so anonymous traffic cannot fill the database.
                let attributed = completion.caller.is_some() || completion.tenant_id.is_some();
                if trace || !attributed {
                    log_completed(&event, &request_id, &completion, code);
                }
                if attributed && let Err(error) = event.finish(db, &completion).await {
                    tracing::error!(%error, "the completed call could not be recorded");
                    if event.read_only {
                        return unavailable();
                    }
                }
                response
            }
            .instrument(span),
        )
        .await
}

/// Query strings are deliberately excluded because callback parameters can carry codes, state, and provider error details.
pub fn path_only(uri: &axum::http::Uri) -> &str {
    uri.path()
}

pub(crate) fn completion_log_enabled(ctx: &AppContext) -> bool {
    ctx.config
        .server
        .middlewares
        .logger
        .as_ref()
        .is_none_or(|logger| logger.enable)
}

pub(crate) fn layer(
    mut router: axum::Router,
    ctx: &AppContext,
    writes_on_read: WritesOnRead,
) -> axum::Router {
    let config = &ctx.config.server.middlewares;
    router = router.layer(axum::middleware::from_fn_with_state(
        AuditState {
            db: ctx.db.clone(),
            trace: completion_log_enabled(ctx),
            writes_on_read,
        },
        log_request,
    ));
    if config.request_id.as_ref().is_none_or(|id| id.enable) {
        router = router.layer(axum::middleware::from_fn(request_id_middleware));
    }
    router
}

/// State for one request: the database that holds the trail, and whether the completed call is also logged.
#[derive(Clone)]
struct AuditState {
    db: DatabaseConnection,
    trace: bool,
    writes_on_read: WritesOnRead,
}

async fn log_request(
    axum::extract::State(state): axum::extract::State<AuditState>,
    mut request: Request,
    next: Next,
) -> Response {
    if request.method() == axum::http::Method::OPTIONS
        || matches!(request.uri().path(), "/_ping" | "/_health" | "/_readiness")
    {
        return next.run(request).await;
    }
    let is_mcp = path_only(request.uri()) == "/mcp";
    if is_mcp && request_id(request.extensions()).is_none() {
        request
            .extensions_mut()
            .insert(AuditRequestId(crate::db::new_id().to_string()));
    }
    let route = request.extensions().get::<MatchedPath>().map_or(
        if is_mcp { "/mcp" } else { "<unmatched>" },
        MatchedPath::as_str,
    );
    let operation = format!("{} {route}", request.method());
    let request_id = request_id(request.extensions()).map(str::to_owned);
    let user_agent = user_agent(request.headers()).to_owned();
    let parameters = rest_parameters(request.uri());
    let call = Call {
        transport: if is_mcp {
            api_events::TrailTransport::McpHttp
        } else {
            api_events::TrailTransport::Rest
        },
        operation: &operation,
        request_id: request_id.as_deref(),
        read_only: request_is_read_only(
            request.method().as_str(),
            request.uri().path(),
            &state.writes_on_read.0,
        ),
        trace: state.trace,
        source_ip: source_ip(request.extensions()),
        user_agent: &user_agent,
        parameters,
    };
    // The request moves into the next layer, so its headers are copied to read the credential afterwards.
    let headers = request.headers().clone();
    let db = state.db.clone();
    let run = async move {
        let response = next.run(request).await;
        if response.status().is_client_error() {
            let credential = crate::controllers::middleware::auth::extract_credential(&headers)
                .or_else(|| crate::controllers::middleware::auth::web_session_cookie(&headers));
            if let Some(credential) = credential {
                rejected_credential(&db, &credential).await;
            }
        }
        response
    };
    track(
        call,
        &state.db,
        run,
        |response: &Response| {
            let status = response.status();
            let outcome = if is_denial(status) {
                api_events::TrailOutcome::Denied
            } else if status.is_client_error() || status.is_server_error() {
                api_events::TrailOutcome::Failed
            } else {
                api_events::TrailOutcome::Success
            };
            (outcome, Some(i64::from(status.as_u16())))
        },
        || {
            crate::controllers::ApiError::from(crate::YorishiroError::BackendUnavailable {
                message: "the call could not be recorded in the audit trail".into(),
            })
            .into_response()
        },
    )
    .await
}

pub(crate) const fn is_denial(status: axum::http::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 403 | 423 | 429)
}

fn rest_parameters(uri: &axum::http::Uri) -> serde_json::Value {
    if uri.path().starts_with("/auth/mcp/") || uri.path().starts_with("/auth/rest/") {
        return serde_json::json!({});
    }
    let path: Vec<serde_json::Value> = uri
        .path()
        .split('/')
        .filter(|segment| Uuid::parse_str(segment).is_ok())
        .map(serde_json::Value::from)
        .collect();
    let query =
        Query::<Vec<(String, String)>>::try_from_uri(uri).map_or_default(|Query(pairs)| pairs);
    let query: Vec<_> = query
        .into_iter()
        .map(|(key, value)| {
            let value = value
                .parse::<u64>()
                .map_or_else(|_| serde_json::Value::from(value), serde_json::Value::from);
            (key, value)
        })
        .collect();
    let mut parameters =
        api_events::identifiers(query.iter().map(|(key, value)| (key.as_str(), value)));
    if !path.is_empty() {
        parameters["path"] = path.into();
    }
    parameters
}
