//! Verifies `App::seed`'s official-templates publisher tenant does not make base's `/setup` wizard read as already set up.

use crate::requests::boot_request_with;

use axum::http::StatusCode;
use loco_rs::app::Hooks;
use yorishiro::App;

#[tokio::test]
async fn setup_still_works_after_hooks_seed_has_run() {
    let overrides = [crate::requests::max_tenants(1)];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        App::seed(&ctx, std::path::Path::new("does-not-need-to-exist"))
            .await
            .expect("Hooks::seed");

        let status = request.get("/setup/status").await;
        assert_eq!(status.status_code(), StatusCode::OK);
        let body: serde_json::Value = status.json();
        assert_eq!(
            body["setup_required"], true,
            "the official tenant Hooks::seed creates must not count against the wizard: {body}"
        );

        let response = request
            .post("/setup")
            .json(&serde_json::json!({
                "email": "owner@example.com",
                "password": "hunter2-hunter2",
                "resource_tags": {"Name": "Owner"},
            }))
            .await;
        assert_eq!(
            response.status_code(),
            201,
            "response: {:?}",
            response.text()
        );
    })
    .await;
}
