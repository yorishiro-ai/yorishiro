//! Checks a signed request's payload hash before the body reaches a handler.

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
use crate::models::access_keys::sigv4;

/// The largest body any route accepts (the import and compute-chunk limit).
const MAX_SIGNED_BODY: usize = 8 * 1024 * 1024;

/// A `SigV4` request signs the hash of its body, so the body is read here and
/// the claimed `x-amz-content-sha256` must match it. Other requests pass
/// through untouched.
pub(crate) async fn verify_signed_payload(
    State(_ctx): State<AppContext>,
    request: Request,
    next: Next,
) -> Response {
    let signed = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 "));
    if !signed {
        return next.run(request).await;
    }
    let rejected = || {
        let (status, body) = YorishiroError::Unauthenticated.into_http_parts();
        (status, Json(body)).into_response()
    };
    let claimed = request
        .headers()
        .get("x-amz-content-sha256")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let (parts, body) = request.into_parts();
    let Ok(bytes) = to_bytes(body, MAX_SIGNED_BODY).await else {
        return rejected();
    };
    let Some(claimed) = claimed else {
        return rejected();
    };
    if claimed != sigv4::sha256_hex(&bytes) {
        return rejected();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
