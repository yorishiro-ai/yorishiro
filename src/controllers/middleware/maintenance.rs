//! Refuses requests while the deployment is in maintenance.
//!
//! Layered in `Hooks::after_routes` so it covers REST and MCP alike, and reads the state on every request so that turning maintenance off takes effect at once.

use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use loco_rs::app::AppContext;

use crate::controllers::ApiError;
use crate::controllers::middleware::access_log::{WritesOnRead, request_is_read_only};
use crate::models::system_maintenance;

/// `/_ping`, `/_health` and `/_readiness` are Loco's health-check routes.
/// Refusing them would make an orchestrator restart a server that is deliberately paused, and the state lives in the database, so a restart would not clear it.
fn always_served(path: &str) -> bool {
    matches!(path, "/_ping" | "/_health" | "/_readiness")
}

/// MCP performs its read-only check at tool dispatch, where the operation is known, so the HTTP request itself counts as a read.
/// The classification is shared with the audit trail, so a route with a write effect is refused here and recorded as a write there.
fn is_write(request: &Request, writes_on_read: &WritesOnRead) -> bool {
    !request_is_read_only(
        request.method().as_str(),
        request.uri().path(),
        &writes_on_read.0,
    )
}

pub(crate) async fn maintenance_guard(
    State((ctx, writes_on_read)): State<(AppContext, WritesOnRead)>,
    request: Request,
    next: Next,
) -> Response {
    if always_served(request.uri().path()) {
        return next.run(request).await;
    }

    let current = match system_maintenance::get(&ctx.db).await {
        Ok(current) => current,
        Err(err) => return ApiError::from(err).into_response(),
    };

    match current.refusal(is_write(&request, &writes_on_read)) {
        // `ApiError` sets `retry-after`: without it a 423 invites an immediate retry, which is the load the mode exists to shed.
        Some(err) => ApiError::from(err).into_response(),
        None => next.run(request).await,
    }
}
