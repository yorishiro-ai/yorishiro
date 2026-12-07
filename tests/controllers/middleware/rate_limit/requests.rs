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
