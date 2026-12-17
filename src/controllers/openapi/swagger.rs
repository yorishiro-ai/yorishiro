//! Serves the generated `OpenAPI` document and Swagger UI.

use aide::{
    openapi::{
        ApiKeyLocation, Info, OAuth2Flow, OAuth2Flows, OpenApi, Parameter, ReferenceOr,
        SecurityScheme,
    },
    transform::TransformOpenApi,
};
use axum::{Json, Router, routing::get};

use crate::models::iam::policy::{Action, Resource};

pub(crate) fn describe(mut transform: TransformOpenApi<'_>) -> TransformOpenApi<'_> {
    let api = transform.inner_mut();
    api.openapi = "3.1.0".into();
    let workspace = Resource::Workspace {
        tenant_id: uuid::Uuid::nil(),
        workspace_id: uuid::Uuid::nil(),
    };
    let workspace_header: Parameter = serde_json::from_value(serde_json::json!({
        "name": crate::models::access_keys::WORKSPACE_HEADER,
        "in": "header",
        "description": "Explicit workspace selection. When omitted, operations that require one workspace may return 422 (`workspace_selection_required`) if several workspaces qualify.",
        "schema": {"type": "string", "format": "uuid"}
    }))
    .expect("workspace header parameter is valid");
    for (_, _, operation) in super::operations_mut(api) {
        let id = operation.operation_id.as_deref();
        if id == Some("GetCallerIdentity")
            || id
                .and_then(Action::from_name)
                .is_some_and(|action| action.applies_to(workspace))
        {
            operation
                .parameters
                .push(ReferenceOr::Item(workspace_header.clone()));
        }
    }
    transform
        .info(Info {
            title: "Yorishiro REST API".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            ..Default::default()
        })
        .security_scheme(
            "basic",
            SecurityScheme::Http {
                scheme: "basic".into(),
                bearer_format: None,
                description: Some("Use the long-term key ID as the username and its secret as the password over HTTPS.".into()),
                extensions: [].into(),
            },
        )
        .security_scheme(
            "session_bearer",
            SecurityScheme::Http {
                scheme: "bearer".into(),
                bearer_format: Some("YSIA or YSWR".into()),
                description: Some("Use a temporary token returned by login or a token endpoint.".into()),
                extensions: [].into(),
            },
        )
        .security_scheme(
            "web_session",
            SecurityScheme::ApiKey {
                location: ApiKeyLocation::Cookie,
                name: crate::controllers::middleware::auth::WEB_SESSION_COOKIE.into(),
                description: Some("Browser-only cookie issued by the Web login endpoints. Requires same-origin HTTPS requests.".into()),
                extensions: [].into(),
            },
        )
        .security_scheme(
            "oauth2",
            SecurityScheme::OAuth2 {
                flows: OAuth2Flows {
                    client_credentials: Some(OAuth2Flow::ClientCredentials {
                        token_url: "/auth/token".into(),
                        refresh_url: None,
                        scopes: [].into(),
                    }),
                    ..OAuth2Flows::default()
                },
                description: Some("Exchange a long-term IAM key for a temporary Bearer token.".into()),
                extensions: [].into(),
            },
        )
        .security_scheme(
            "bearer_auth",
            SecurityScheme::Http {
                scheme: "bearer".into(),
                bearer_format: Some("yorishiro-access-key".into()),
                description: Some("Use a legacy `ysr_...` key directly as the Bearer token. A long-term `YKIA...` key is not accepted here; send it with HTTP Basic.".into()),
                extensions: [].into(),
            },
        )
}

pub(crate) fn mount(router: Router, document: OpenApi) -> Router {
    router
        .route(
            "/docs",
            get(aide::swagger::Swagger::new("/docs/openapi.json")
                .with_title("Yorishiro REST API")
                .axum_handler()),
        )
        .route(
            "/docs/openapi.json",
            get(move || async move { Json(document) }),
        )
}
