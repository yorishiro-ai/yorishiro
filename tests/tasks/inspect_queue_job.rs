use std::time::Duration;

use axum::http::StatusCode;
use futures::FutureExt;
use loco_rs::app::AppContext;
use loco_rs::task::Vars;
use sea_orm::{EntityTrait, TransactionTrait};
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::queue_job_dispatch_outbox;
use yorishiro::models::queue_job_lifecycles::{Enqueue, Entity};
use yorishiro::workers::embedding_sync::WorkerClass;

use crate::requests::fixtures::{TenantArgs, TestTenant};
use crate::requests::{boot_request, boot_request_with};

#[expect(
    clippy::future_not_send,
    reason = "the HTTP test harness uses a thread-local future"
)]
async fn submit_import(request: &loco_rs::TestServer, key: &str) -> Uuid {
    let accepted = request
        .post("/api/import-jobs")
        .add_header("Authorization", format!("Bearer {key}"))
        .text("")
        .await;
    accepted.assert_status(StatusCode::ACCEPTED);
    serde_json::from_value(accepted.json::<Value>()["import_job_id"].clone()).unwrap()
}

fn cli_config(ctx: &AppContext, directory: &std::path::Path) -> std::process::Command {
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

async fn inspect_output(ctx: &AppContext, id: Uuid) -> Value {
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
    boot_request::<App, _, _>(|_request, ctx| async move {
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

        queue_job_dispatch_outbox::record(
            &ctx.db,
            Enqueue {
                id,
                job_name: "diagnostics-test",
                worker_class: WorkerClass::Shared,
                workspace_id: None,
                plan: None,
                concurrency_key: Some("shared:shared"),
                concurrency_limit: Some(1),
            },
            serde_json::json!({"fixture": "not diagnostic output"}),
            "diagnostics-test".into(),
            Some("job-target:shared".into()),
            Some(vec!["job-target:shared".into()]),
        )
        .await
        .unwrap();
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

#[tokio::test]
async fn queue_diagnostics_tracks_work_before_and_after_a_consumer_starts() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let status_path = format!("/api/import-jobs/{id}");
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"recover_worker_dispatches".to_owned()),
            &Vars::default(),
        )
        .await
        .unwrap();
        let observed = inspect_output(&ctx, id).await;
        assert_eq!(observed["dispatch_state"], "published");
        assert_eq!(observed["state"], "queued");
        assert_eq!(observed["worker_availability"], "unknown");
        assert_eq!(observed.get("worker_lease_until"), Some(&Value::Null));
        assert_eq!(observed["target_worker_availability"], "unknown");
        assert_eq!(
            observed.get("target_worker_lease_until"),
            Some(&Value::Null)
        );
        assert_eq!(observed["dispatch_target"], "job-target:shared");
        assert!(observed["published_at"].is_string());
        let queued = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.first_admitted_at, None);

        crate::requests::jobs::finish_via_api(&request, &ctx, id, &tenant.api_key, &status_path)
            .await;
        let completed = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.first_admitted_at, completed.admitted_at);
        assert!(completed.first_admitted_at.unwrap() >= queued.enqueue_at);
    })
    .await;
}

#[tokio::test]
async fn queue_diagnostics_observes_an_idle_worker_until_its_poll_becomes_stale() {
    use sea_orm::{ColumnTrait, QueryFilter, sea_query::Expr};
    use yorishiro::models::_entities::queue_worker_polls as polls;

    let overrides = [("queue.num_workers", 1.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let before = inspect_output(&ctx, id).await;
        assert_eq!(before["target_poll_status"], "unknown");

        let directory = tempfile::tempdir().unwrap();
        let tag = "job-target:shared";
        let mut child = cli_config(&ctx, directory.path())
            .args(["start", &format!("--worker={tag}")])
            .spawn()
            .unwrap();
        let outcome = std::panic::AssertUnwindSafe(async {
            let observed_at = crate::requests::jobs::wait_until(
                "the worker polls again after completing the only job",
                Duration::from_secs(25),
                || async {
                    let job = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
                    let completed_at = job.completed_at?;
                    let poll = polls::Entity::find_by_id(tag).one(&ctx.db).await.unwrap()?;
                    (poll.last_poll_at > completed_at).then_some(poll.last_poll_at)
                },
            )
            .await;
            let idle = inspect_output(&ctx, id).await;
            assert_eq!(idle["state"], "completed");
            assert_eq!(idle["target_worker_availability"], "unknown");
            assert_eq!(idle["target_poll_status"], "recent");
            assert_eq!(idle["dispatch_target"], tag);
            let timestamp = idle["target_last_poll_at"].as_str().unwrap();
            assert!(chrono::DateTime::parse_from_rfc3339(timestamp).unwrap() >= observed_at);
            idle
        })
        .catch_unwind()
        .await;
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        assert!(!child.wait().unwrap().success());
        let idle = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));

        let queued_id = submit_import(&request, &tenant.api_key).await;
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"recover_worker_dispatches".to_owned()),
            &Vars::default(),
        )
        .await
        .unwrap();
        let queued = inspect_output(&ctx, queued_id).await;
        assert_eq!(queued["dispatch_state"], "published");
        assert_eq!(queued["dispatch_target"], idle["dispatch_target"]);

        // Expire the observation without a wall-clock sleep.
        polls::Entity::update_many()
            .filter(polls::Column::Tag.eq(tag))
            .col_expr(
                polls::Column::LastPollAt,
                Expr::val(chrono::Utc::now().fixed_offset() - chrono::TimeDelta::minutes(1)),
            )
            .exec(&ctx.db)
            .await
            .unwrap();
        let stopped = inspect_output(&ctx, queued_id).await;
        assert_eq!(stopped["target_poll_status"], "stale");
        assert_eq!(stopped["dispatch_target"], queued["dispatch_target"]);
        assert_eq!(stopped["published_at"], queued["published_at"]);
        assert_eq!(stopped["state"], "queued");
        assert_eq!(stopped["attempt"], 0);
    })
    .await;
}

#[tokio::test]
async fn queue_diagnostics_reports_the_expired_lease_of_a_stopped_worker() {
    let overrides = [("queue.num_workers", 1.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        // PostgreSQL can hold the import's advisory lock without blocking lifecycle admission.
        if ctx.db.get_database_backend() != sea_orm::DatabaseBackend::Postgres {
            return;
        }
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let blocker = ctx.db.begin().await.unwrap();
        yorishiro::db::lock_for_update(&blocker, &format!("import:{id}"))
            .await
            .unwrap();

        let directory = tempfile::tempdir().unwrap();
        let mut child = cli_config(&ctx, directory.path())
            .args(["start", "--worker=job-target:shared"])
            .spawn()
            .unwrap();
        let outcome = std::panic::AssertUnwindSafe(async {
            let attempt = crate::requests::jobs::wait_until(
                "the worker takes a lease before blocking on the import",
                Duration::from_secs(20),
                || async {
                    let row = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
                    row.lease_until.map(|_| row.attempt)
                },
            )
            .await;
            let waiting_id = submit_import(&request, &tenant.api_key).await;
            crate::requests::jobs::wait_until(
                "the waiting job is published",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting_id)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .and_then(|job| job.provider_job_id)
                },
            )
            .await;
            let active = inspect_output(&ctx, id).await;
            let waiting = inspect_output(&ctx, waiting_id).await;
            assert_eq!(waiting["state"], "queued");
            assert_eq!(waiting["worker_availability"], "unknown");
            assert_eq!(waiting["target_worker_availability"], "lease_active");
            assert_eq!(
                waiting["target_worker_lease_until"],
                active["worker_lease_until"]
            );
            (attempt, active, waiting_id, waiting)
        })
        .catch_unwind()
        .await;
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        blocker.rollback().await.unwrap();
        let (attempt, active, waiting_id, waiting) =
            outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        assert!(
            !status.success(),
            "the worker must stop before it completes"
        );
        assert_eq!(active["worker_availability"], "lease_active");
        assert!(active["worker_lease_until"].is_string());

        // Move the stopped worker's lease into the past without waiting for the lease period.
        let now = chrono::Utc::now().fixed_offset();
        let expired = now - chrono::TimeDelta::seconds(1);
        assert!(
            Entity::renew_at(
                &ctx.db,
                id,
                attempt,
                expired - yorishiro::models::queue_job_lifecycles::lease_duration(),
            )
            .await
            .unwrap()
        );
        let lost = inspect_output(&ctx, id).await;
        assert_eq!(lost["worker_availability"], "lease_expired");
        let deadline =
            chrono::DateTime::parse_from_rfc3339(lost["worker_lease_until"].as_str().unwrap())
                .unwrap();
        assert!(deadline < now);
        assert_eq!(lost["dispatch_target"], active["dispatch_target"]);
        assert_eq!(lost["published_at"], active["published_at"]);
        assert_eq!(lost["attempt"], attempt);
        assert_eq!(lost["state"], "running");
        let after_loss = inspect_output(&ctx, waiting_id).await;
        assert_eq!(after_loss["target_worker_availability"], "unknown");
        assert!(after_loss["target_worker_lease_until"].is_null());
        assert_eq!(after_loss["dispatch_target"], waiting["dispatch_target"]);
        assert_eq!(after_loss["published_at"], waiting["published_at"]);
        assert_eq!(after_loss["state"], "queued");
        assert_eq!(after_loss["attempt"], 0);
    })
    .await;
}
