//! Checks a signed request's payload hash before the body reaches a handler.

use std::time::Duration;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::{IntoResponse, Response},
};
use loco_rs::app::AppContext;

use crate::error::YorishiroError;
use crate::models::access_keys::{Entity, sigv4};

/// The largest body any route accepts (the import and compute-chunk limit).
const MAX_SIGNED_BODY: usize = 8 * 1024 * 1024;
/// The body is read before the signature is checked, so a client that stalls is dropped.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A `SigV4` request signs the hash of its body, so the body is read here and the claimed `x-amz-content-sha256` must match it. Other requests pass through untouched.
///
/// Nothing is read unless the header parses, names an existing active key and claims a payload hash.
pub(crate) async fn verify_signed_payload(
    State(ctx): State<AppContext>,
    request: Request,
    next: Next,
) -> Response {
    let Some(header) = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .filter(|value| value.starts_with("AWS4-HMAC-SHA256 "))
    else {
        return next.run(request).await;
    };
    let rejected = |error: YorishiroError| {
        let (status, body) = error.into_http_parts();
        (status, Json(body)).into_response()
    };
    let authorization = match sigv4::parse(header) {
        Ok(authorization) => authorization,
        Err(error) => return rejected(error),
    };
    if let Err(error) = Entity::signing_key_exists(&ctx, &authorization).await {
        return rejected(error);
    }
    let Some(claimed) = request
        .headers()
        .get("x-amz-content-sha256")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
    else {
        return rejected(YorishiroError::Unauthenticated);
    };
    let (parts, body) = request.into_parts();
    let Ok(Ok(bytes)) =
        tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, MAX_SIGNED_BODY)).await
    else {
        return rejected(YorishiroError::Unauthenticated);
    };
    if claimed != sigv4::sha256_hex(&bytes) {
        return rejected(YorishiroError::Unauthenticated);
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
