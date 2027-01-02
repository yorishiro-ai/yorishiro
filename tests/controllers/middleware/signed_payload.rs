use axum::body::Body;
use axum::http::{Request, StatusCode};
use loco_rs::app::{AppContext, Hooks};
use tower::ServiceExt;
use yorishiro::App;

use crate::requests::fixtures::{self, TenantArgs, TestTenant};

/// Sends a request whose body never arrives, so only a response that does not wait for it completes.
async fn send_without_body(ctx: &AppContext, access_key_id: &str) -> StatusCode {
    let router = App::routes(ctx)
        .to_router::<App>(ctx.clone(), axum::Router::new())
        .unwrap();
    let router = App::after_routes(router, ctx).await.unwrap();
    let signature = "0".repeat(64);
    let request = Request::post("/api/entities")
        .header(
            "authorization",
            format!(
                "AWS4-HMAC-SHA256 Credential={access_key_id}/20270101/us-east-1/yorishiro/aws4_request, SignedHeaders=host, Signature={signature}"
            ),
        )
        .header("x-amz-content-sha256", signature)
        .body(Body::from_stream(futures::stream::pending::<
            Result<Vec<u8>, std::io::Error>,
        >()))
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), router.oneshot(request))
        .await
        .expect("the response must not wait for the body")
        .unwrap()
        .status()
}

#[tokio::test]
async fn an_unknown_key_is_refused_before_the_body_is_read() {
    crate::requests::boot_request::<App, _, _>(|_request, ctx| async move {
        assert_eq!(
            send_without_body(&ctx, "unknown").await,
            StatusCode::UNAUTHORIZED
        );
    })
    .await;
}

#[tokio::test]
async fn the_network_allow_list_is_checked_before_a_signed_body() {
    crate::requests::boot_request_with::<App, _, _>(
        &[(
            "settings.http_allowed_networks",
            serde_json::json!(["10.0.0.0/8"]),
        )],
        |_request, ctx| async move {
            assert_eq!(
                send_without_body(&ctx, "unknown").await,
                StatusCode::FORBIDDEN
            );
        },
    )
    .await;
}

/// A `%` followed by a multibyte character is not an escape, and must not panic the signature check.
#[tokio::test]
async fn a_malformed_percent_escape_is_an_ordinary_rejection() {
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let administrator =
            fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id).await;
        let session = fixtures::issue_login(&ctx.db, tenant.tenant_id, Some(administrator)).await;
        let (access_key_id, _, token) = session.parts().unwrap();
        let router = App::routes(&ctx)
            .to_router::<App>(ctx.clone(), axum::Router::new())
            .unwrap();
        let router = App::after_routes(router, &ctx).await.unwrap();
        let now = chrono::Utc::now();
        let signed = Request::get("/api/caller-identity?q=%\u{e9}")
            .header(
                "authorization",
                format!(
                    "AWS4-HMAC-SHA256 Credential={access_key_id}/{}/us-east-1/yorishiro/aws4_request, SignedHeaders=host;x-amz-security-token, Signature={}",
                    now.format("%Y%m%d"),
                    "0".repeat(64)
                ),
            )
            .header("host", "localhost")
            .header("x-amz-date", now.format("%Y%m%dT%H%M%SZ").to_string())
            .header("x-amz-security-token", token)
            .header(
                "x-amz-content-sha256",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            )
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.oneshot(signed).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    })
    .await;
}
