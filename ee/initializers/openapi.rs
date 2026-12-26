//! Leaves the enterprise operations out of `/docs/openapi.json` while no licence is active.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use loco_rs::app::{AppContext, Initializer};
use loco_rs::prelude::async_trait;
use loco_rs::{Error, Result};

use crate::edition::ee::controllers::middleware::edition;

/// The base serves one document built at startup, so the licence is checked on each request for it.
pub(crate) struct LicensedOpenApi;

#[async_trait]
impl Initializer for LicensedOpenApi {
    fn name(&self) -> String {
        "licensed-openapi".to_string()
    }

    async fn after_routes(&self, router: Router, ctx: &AppContext) -> Result<Router> {
        let api = ctx
            .shared_store
            .get::<aide::openapi::OpenApi>()
            .ok_or_else(|| Error::Message("OpenAPI document missing".into()))?;
        let mut document = serde_json::to_value(api).map_err(Error::wrap)?;
        remove_enterprise_operations(&mut document);
        let document = Bytes::from(serde_json::to_vec(&document).map_err(Error::wrap)?);
        Ok(router.layer(axum::middleware::from_fn_with_state(
            (ctx.clone(), Arc::new(document)),
            serve,
        )))
    }
}

/// Every enterprise route group carries the `enterprise` tag.
fn remove_enterprise_operations(document: &mut serde_json::Value) {
    let Some(paths) = document["paths"].as_object_mut() else {
        return;
    };
    paths.retain(|_, item| {
        let Some(operations) = item.as_object_mut() else {
            return true;
        };
        operations.retain(|_, operation| {
            !operation["tags"]
                .as_array()
                .is_some_and(|tags| tags.iter().any(|tag| tag == "enterprise"))
        });
        !operations.is_empty()
    });
}

/// Replaces only the body of a successful answer, so the base's own guards and headers still apply.
async fn serve(
    State((ctx, community)): State<(AppContext, Arc<Bytes>)>,
    request: Request,
    next: Next,
) -> Response {
    let replace = request.method() == Method::GET
        && request.uri().path() == "/docs/openapi.json"
        && !edition::is_active(&ctx);
    let response = next.run(request).await;
    if !replace || response.status() != StatusCode::OK {
        return response;
    }
    let (mut parts, _) = response.into_parts();
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.remove(header::CONTENT_ENCODING);
    Response::from_parts(parts, Body::from(Bytes::clone(&community)))
}
