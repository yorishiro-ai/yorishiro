use axum::http::StatusCode;
use serde_json::json;
use yorishiro::App;

use crate::requests::boot_request_with;

#[tokio::test]
async fn configured_network_blocks_all_public_transports_from_the_same_peer() {
    let hosts = ("settings.http_allowed_networks", json!(["192.0.2.0/24"]));
    boot_request_with::<App, _, _>(&[hosts], |request, _| async move {
        for path in ["/docs/", "/docs/openapi.json", "/api/schemas", "/mcp"] {
            request
                .get(path)
                .add_header("X-Forwarded-For", "192.0.2.1")
                .await
                .assert_status(StatusCode::FORBIDDEN);
        }
        request.get("/_ping").await.assert_status_ok();
    })
    .await;
}

#[tokio::test]
async fn allowed_peer_reaches_docs_but_still_needs_an_api_key() {
    let hosts = (
        "settings.http_allowed_networks",
        json!(["127.0.0.0/8", "::1/128"]),
    );
    boot_request_with::<App, _, _>(&[hosts], |request, _| async move {
        request.get("/docs/openapi.json").await.assert_status_ok();
        request
            .get("/api/schemas")
            .await
            .assert_status(StatusCode::UNAUTHORIZED);
    })
    .await;
}

#[tokio::test]
async fn forwarded_source_decides_the_allow_list_when_configured() {
    let hosts = ("settings.http_allowed_networks", json!(["192.0.2.0/24"]));
    let source = (
        "server.middlewares.remote_ip.source",
        json!("RightmostXForwardedFor"),
    );
    let proxies = (
        "settings.trusted_proxies",
        json!(["127.0.0.0/8", "::1/128"]),
    );
    boot_request_with::<App, _, _>(&[hosts, source, proxies], |request, _| async move {
        request
            .get("/docs/openapi.json")
            .add_header("X-Forwarded-For", "192.0.2.1")
            .await
            .assert_status_ok();
        request
            .get("/docs/openapi.json")
            .add_header("X-Forwarded-For", "203.0.113.9")
            .await
            .assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}

#[tokio::test]
async fn a_forwarding_header_from_an_untrusted_peer_is_ignored() {
    let hosts = ("settings.http_allowed_networks", json!(["192.0.2.0/24"]));
    let source = (
        "server.middlewares.remote_ip.source",
        json!("RightmostXForwardedFor"),
    );
    let proxies = ("settings.trusted_proxies", json!(["198.51.100.0/24"]));
    boot_request_with::<App, _, _>(&[hosts, source, proxies], |request, _| async move {
        request
            .get("/docs/openapi.json")
            .add_header("X-Forwarded-For", "192.0.2.1")
            .await
            .assert_status(StatusCode::FORBIDDEN);
    })
    .await;
}
