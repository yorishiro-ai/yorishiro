use axum::http::StatusCode;
use loco_rs::task::Vars;
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::system_maintenance::{self, MaintenanceMode};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

fn assert_drain_conflict(error: loco_rs::Error, expected: &str) {
    let loco_rs::Error::CustomError(StatusCode::CONFLICT, detail) = error else {
        panic!("expected a cutover drain conflict: {error:?}");
    };
    assert!(
        detail.errors.unwrap()["error"]["message"]
            .as_str()
            .unwrap()
            .contains(expected)
    );
}

#[tokio::test]
async fn cutover_drain_status_waits_for_accepted_jobs() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let task = "cutover_drain_status".to_owned();
        let vars = Vars::from_cli_args(Vec::new());
        let check = async || loco_rs::boot::run_task::<App>(&ctx, Some(&task), &vars).await;

        assert_drain_conflict(check().await.unwrap_err(), "enter full_lock maintenance");
        system_maintenance::set(&ctx.db, MaintenanceMode::ReadOnly, 30, None)
            .await
            .unwrap();
        assert_drain_conflict(check().await.unwrap_err(), "enter full_lock maintenance");
        system_maintenance::set(&ctx.db, MaintenanceMode::Off, 30, None)
            .await
            .unwrap();
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .text("")
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id: Uuid = accepted.json::<Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        system_maintenance::set(&ctx.db, MaintenanceMode::FullLock, 30, None)
            .await
            .unwrap();
        request.get("/_ping").await.assert_status_ok();
        let refused = request
            .post("/api/import-jobs")
            .add_header("Authorization", &auth)
            .text("")
            .await;
        refused.assert_status(StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(refused.headers()["retry-after"], "30");
        assert_drain_conflict(
            check().await.unwrap_err(),
            "application drain not confirmed",
        );
        let bounded = Vars::from_cli_args(vec![("timeout_seconds".into(), "1".into())]);
        let error = loco_rs::boot::run_task::<App>(&ctx, Some(&task), &bounded)
            .await
            .unwrap_err();
        assert_drain_conflict(error, "application drain not confirmed");

        crate::requests::jobs::finish_job(&ctx, id, "completed", None).await;
        check().await.unwrap();
    })
    .await;
}
