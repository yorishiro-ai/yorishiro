use crate::requests::boot_request;
use axum::http::StatusCode;
use yorishiro::App;

#[tokio::test]
async fn auth_endpoints_are_rate_limited() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let mut last_status = 200;
        for _ in 0..15 {
            let response = request
                .post("/auth/root/login")
                .json(&serde_json::json!({ "email": "nobody@example.com", "password": "wrong" }))
                .await;
            last_status = response.status_code().as_u16();
        }
        assert_eq!(
            last_status, 429,
            "YORISHIRO_AUTH_RATE_LIMIT_MAX defaults to 10 per window; 15 attempts must exhaust it"
        );
        let limited = request
            .post("/auth/tenant/login")
            .json(&serde_json::json!({"tenant_id":uuid::Uuid::new_v4(),"user_name":"nobody", "password":"wrong"}))
            .await;
        limited.assert_status(StatusCode::TOO_MANY_REQUESTS);
        let retry_after: u32 = limited.headers()[axum::http::header::RETRY_AFTER]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&retry_after), "{retry_after}");
        assert_eq!(limited.json::<serde_json::Value>()["error"]["code"], "rate_limited");
    })
    .await;
}

#[tokio::test]
async fn addresses_of_one_ipv6_network_share_a_bucket() {
    let source = (
        "server.middlewares.remote_ip.source",
        serde_json::json!("RightmostXForwardedFor"),
    );
    let proxies = (
        "settings.trusted_proxies",
        serde_json::json!(["127.0.0.0/8", "::1/128"]),
    );
    crate::requests::boot_request_with::<App, _, _>(
        &[source, proxies],
        |request, _ctx| async move {
            let attempt =
                |address: String| {
                    request
                .post("/auth/root/login")
                .add_header("X-Forwarded-For", address)
                .json(&serde_json::json!({ "email": "nobody@example.com", "password": "wrong" }))
                };
            let mut last = StatusCode::OK;
            for n in 0..15 {
                last = attempt(format!("2001:db8:0:0:{n:x}::1"))
                    .await
                    .status_code();
            }
            assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
            let other_network = attempt("2001:db8:0:1::1".into()).await;
            assert_ne!(other_network.status_code(), StatusCode::TOO_MANY_REQUESTS);
        },
    )
    .await;
}

#[tokio::test]
async fn first_run_setup_is_rate_limited() {
    boot_request::<App, _, _>(|request, _ctx| async move {
        let mut last = StatusCode::OK;
        for _ in 0..15 {
            last = request
                .post("/setup")
                .json(&serde_json::json!({ "email": "owner@example.com", "password": "short" }))
                .await
                .status_code();
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    })
    .await;
}
