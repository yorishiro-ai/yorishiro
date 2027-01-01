use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
use loco_rs::app::AppContext;
use loco_rs::task::Vars;
use sea_orm::EntityTrait;
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::queue_job_dispatch_outbox;
use yorishiro::models::queue_job_lifecycles::Entity;

#[expect(
    clippy::future_not_send,
    reason = "the HTTP test harness uses a thread-local future"
)]
pub(crate) async fn submit_import(request: &loco_rs::TestServer, key: &str) -> Uuid {
    let accepted = request
        .post("/api/import-jobs")
        .add_header("Authorization", format!("Bearer {key}"))
        .text("")
        .await;
    accepted.assert_status(StatusCode::ACCEPTED);
    serde_json::from_value(accepted.json::<Value>()["import_job_id"].clone()).unwrap()
}

pub(crate) fn cli_config(ctx: &AppContext, directory: &std::path::Path) -> std::process::Command {
    let mut config = ctx.config.clone();
    config.logger.enable = false;
    config.database.auto_migrate = false;
    config.database.dangerously_truncate = false;
    config.database.dangerously_recreate = false;
    std::fs::write(
        directory.join("development.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_yorishiro"));
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("LOCO_ENV", "development")
        .env("LOCO_CONFIG_FOLDER", directory);
    command
}

pub(crate) async fn inspect_output(ctx: &AppContext, id: Uuid) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let mut command = cli_config(ctx, directory.path());
    tokio::task::spawn_blocking(move || {
        let _directory = directory;
        let output = command
            .args(["task", "inspect_queue_job", &format!("job_id:{id}")])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "inspect_queue_job failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn inspect_queue_job_reads_an_accepted_job_without_admitting_it() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let name = "inspect_queue_job".to_owned();
        let id = Uuid::now_v7();
        let vars = Vars::from_cli_args(vec![("job_id".into(), id.to_string())]);
        let error = loco_rs::boot::run_task::<App>(&ctx, Some(&name), &vars)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            loco_rs::Error::CustomError(StatusCode::NOT_FOUND, _)
        ));

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let pending = inspect_output(&ctx, id).await;
        assert_eq!(pending["dispatch_state"], "unconfirmed");
        assert_eq!(pending["dispatch_target"], "job-target:shared");
        assert_eq!(pending["worker_availability"], "unknown");
        assert!(pending.get("payload").is_none());

        let claim = Uuid::now_v7();
        assert!(
            queue_job_dispatch_outbox::claim_dispatch(&ctx.db, id, claim, 60)
                .await
                .unwrap()
                .is_some()
        );
        let claimed = inspect_output(&ctx, id).await;
        assert_eq!(claimed["dispatch_state"], "claimed");
        assert_eq!(claimed["worker_availability"], "unknown");
        assert!(claimed.get("claim_token").is_none());
        let job = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(job.status, "queued");
        assert_eq!(job.attempt, 0);
        assert!(job.first_admitted_at.is_none());
    })
    .await;
}
