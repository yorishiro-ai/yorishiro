use std::time::Duration;

use axum::http::StatusCode;
use futures::FutureExt;
use loco_rs::app::AppContext;
use loco_rs::task::Vars;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set, TransactionTrait};
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;
use yorishiro::models::queue_job_dispatch_outbox;
use yorishiro::models::queue_job_lifecycles::Entity;
#[cfg(feature = "enterprise")]
use yorishiro::{models::queue_job_lifecycles::Enqueue, workers::embedding_sync::WorkerClass};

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

async fn requeue_stopped_jobs(ctx: &AppContext) {
    let directory = tempfile::tempdir().unwrap();
    let mut command = cli_config(ctx, directory.path());
    let output = tokio::task::spawn_blocking(move || {
        let _directory = directory;
        command
            .args(["jobs", "requeue", "--from-age", "0"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "jobs requeue failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[expect(
    clippy::future_not_send,
    reason = "the HTTP test harness uses a thread-local future"
)]
async fn assert_recovered(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    key: &str,
    id: Uuid,
    before: &Value,
    expected_attempt: i32,
) {
    crate::requests::jobs::finish_via_api(request, ctx, id, key, &format!("/api/import-jobs/{id}"))
        .await;
    let recovered = inspect_output(ctx, id).await;
    assert_eq!(recovered["state"], "completed");
    assert_eq!(recovered["dispatch_target"], before["dispatch_target"]);
    assert_eq!(recovered["published_at"], before["published_at"]);
    assert_eq!(recovered["attempt"], expected_attempt);
    if !before["first_admitted_at"].is_null() {
        assert_eq!(recovered["first_admitted_at"], before["first_admitted_at"]);
    }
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

#[tokio::test]
async fn queue_diagnostics_tracks_work_before_and_after_a_consumer_starts() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let status_path = format!("/api/import-jobs/{id}");
        let dispatch = Outbox::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(dispatch.lifecycle_id, Some(id));
        assert_eq!(dispatch.payload["lifecycle_id"], id.to_string());
        let staging_id = dispatch.payload["staging_id"].as_str().unwrap();
        let diagnostic = format!("{dispatch:?}");
        assert!(diagnostic.contains("[REDACTED]"));
        assert!(!diagnostic.contains(staging_id));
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
        assert!(queued.provider_job_id.is_some());

        crate::requests::jobs::finish_via_api(&request, &ctx, id, &tenant.api_key, &status_path)
            .await;
        let completed = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.first_admitted_at, completed.admitted_at);
        assert!(completed.first_admitted_at.unwrap() >= queued.enqueue_at);
        assert_eq!(completed.provider_job_id, queued.provider_job_id);
    })
    .await;
}

#[tokio::test]
async fn recovery_publishes_a_fresh_import_behind_a_full_batch_of_claimed_imports() {
    use chrono::{TimeDelta, Utc};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut claimed = Vec::with_capacity(100);
        for _ in 0..100 {
            let id = submit_import(&request, &tenant.api_key).await;
            // Simulate an interrupted publisher whose lease outlasts the retry cooldown.
            let mut row = Outbox::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .into_active_model();
            row.last_attempt_at = Set(Some((Utc::now() - TimeDelta::minutes(2)).fixed_offset()));
            row.claim_token = Set(Some(Uuid::now_v7().to_string()));
            row.claim_until = Set(Some((Utc::now() + TimeDelta::minutes(10)).fixed_offset()));
            row.update(&ctx.db).await.unwrap();
            claimed.push(id);
        }
        let fresh = submit_import(&request, &tenant.api_key).await;
        assert!(claimed.iter().all(|id| *id < fresh));
        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"recover_worker_dispatches".to_owned()),
            &Vars::default(),
        )
        .await
        .unwrap();
        let queue = ctx.queue_provider.as_ref().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let dump = queue.dump(directory.path(), None, None).await.unwrap();
        let jobs: Vec<loco_rs::bgworker::Job> =
            serde_json::from_slice(&std::fs::read(dump).unwrap()).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].data["lifecycle_id"], fresh.to_string());
        assert_eq!(
            jobs[0].data["actor"]["workspace_id"],
            tenant.workspace_id.to_string()
        );
        crate::requests::jobs::finish_via_api(
            &request,
            &ctx,
            fresh,
            &tenant.api_key,
            &format!("/api/import-jobs/{fresh}"),
        )
        .await;
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn inspect_queue_job_applies_the_approved_plan_objectives() {
    use chrono::TimeDelta;

    boot_request::<App, _, _>(|_request, ctx| async move {
        for (plan, seconds) in [("pro", 60), ("team", 15)] {
            for (delay_ms, expected) in [(seconds * 1_000, "met"), (seconds * 1_000 + 1, "missed")]
            {
                let id = Uuid::now_v7();
                Entity::record_enqueue(
                    &ctx.db,
                    Enqueue {
                        id,
                        job_name: "queue-start-objective",
                        worker_class: WorkerClass::Shared,
                        workspace_id: None,
                        plan: Some(plan),
                        concurrency_key: None,
                        concurrency_limit: None,
                    },
                )
                .await
                .unwrap();
                let queued = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
                let admitted_at = queued.enqueue_at + TimeDelta::milliseconds(delay_ms);
                Entity::start_at(&ctx.db, id, admitted_at).await.unwrap();

                let diagnostic = inspect_output(&ctx, id).await;
                assert_eq!(diagnostic["start_objective_seconds"], seconds, "{plan}");
                assert_eq!(diagnostic["queue_start_ms"], delay_ms, "{plan}");
                assert_eq!(diagnostic["start_objective"], expected, "{plan}");
            }
        }
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn a_saturated_import_waits_for_capacity_on_its_original_target() {
    use crate::requests::jobs::{queue_for_tag, wait_until};
    use loco_rs::app::Hooks;
    use yorishiro::models::queue_job_lifecycles::Admission;
    use yorishiro::workers::target::WorkerTarget;

    if !crate::require_postgres_backend() {
        return;
    }
    let overrides = [
        ("initializers.plan_policy_enabled", "true".into()),
        ("initializers.worker_admission.shared", "1".into()),
        ("queue.num_workers", 2.into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let first = submit_import(&request, &tenant.api_key).await;
        let blocker = ctx.db.begin().await.unwrap();
        yorishiro::db::lock_for_update(&blocker, &format!("import:{first}"))
            .await
            .unwrap();
        let tag = WorkerTarget::Shared.job_tag();
        let mut worker_ctx = ctx.clone();
        let queue = queue_for_tag(&mut worker_ctx, tag.clone()).await;
        let running = queue.clone();
        let worker = tokio::spawn(async move { running.run(vec![tag]).await });
        let outcome = std::panic::AssertUnwindSafe(async {
            let active = wait_until(
                "the first import holds the slot",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(first)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "running")
                },
            )
            .await;
            let waiting = submit_import(&request, &tenant.api_key).await;
            let deferred = wait_until(
                "the second import is deferred",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "retrying")
                },
            )
            .await;
            assert_eq!(deferred.concurrency_limit, Some(1));
            assert_eq!(deferred.concurrency_key, active.concurrency_key);
            assert_eq!(deferred.attempt, 0);
            assert!(deferred.first_admitted_at.is_none());
            let retry_at = deferred.retry_at.expect("saturation schedules a retry");
            assert!(retry_at > deferred.updated_at);
            assert_eq!(
                Entity::start_at(&ctx.db, waiting, deferred.updated_at)
                    .await
                    .unwrap(),
                Admission::NotDue
            );
            let saturated = inspect_output(&ctx, waiting).await;
            assert_eq!(saturated["capacity"], "saturated");
            assert_eq!(saturated["dispatch_target"], WorkerTarget::Shared.job_tag());
            assert!(saturated["queue_start_ms"].is_null());
            blocker.rollback().await.unwrap();
            let completed = wait_until(
                "the deferred import completes",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "completed")
                },
            )
            .await;
            assert_eq!(completed.attempt, 1);
            assert_eq!(completed.first_admitted_at, completed.admitted_at);
            assert!(completed.first_admitted_at.unwrap() >= retry_at);
            let diagnostic = inspect_output(&ctx, waiting).await;
            assert_eq!(
                diagnostic["dispatch_target"],
                WorkerTarget::Shared.job_tag()
            );
            assert!(diagnostic["queue_start_ms"].is_u64());
        })
        .catch_unwind()
        .await;
        App::on_shutdown(&worker_ctx).await;
        queue.shutdown().unwrap();
        let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
        queue.close().await.unwrap();
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        drained.unwrap().unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_replacement_worker_recovers_stalled_work_on_the_original_target() {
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

        assert_stopped_worker_lease_expires(&ctx, id, attempt, &active).await;
        let after_loss = inspect_output(&ctx, waiting_id).await;
        assert_eq!(after_loss["target_worker_availability"], "unknown");
        assert!(after_loss["target_worker_lease_until"].is_null());
        assert_eq!(after_loss["dispatch_target"], waiting["dispatch_target"]);
        assert_eq!(after_loss["published_at"], waiting["published_at"]);
        assert_eq!(after_loss["state"], "queued");
        assert_eq!(after_loss["attempt"], 0);

        // This isolated queue has no live consumer. Production uses the configured reaper age.
        requeue_stopped_jobs(&ctx).await;
        for (job_id, before, expected_attempt) in
            [(id, active, attempt + 1), (waiting_id, waiting, 1)]
        {
            assert_recovered(
                &request,
                &ctx,
                &tenant.api_key,
                job_id,
                &before,
                expected_attempt,
            )
            .await;
        }

        assert_recovered_attempts_in_trail(&ctx, id, attempt).await;
    })
    .await;
}

async fn assert_recovered_attempts_in_trail(ctx: &AppContext, id: Uuid, attempt: i32) {
    use sea_orm::{ColumnTrait, QueryFilter, QueryOrder};
    use yorishiro::models::_entities::api_events;

    let events = api_events::Entity::find()
        .filter(api_events::Column::JobId.eq(id))
        .filter(api_events::Column::Phase.eq("started"))
        .order_by_asc(api_events::Column::Id)
        .all(&ctx.db)
        .await
        .unwrap();
    let attempts: Vec<_> = events.iter().map(|event| event.attempt).collect();
    assert_eq!(attempts, [Some(attempt), Some(attempt + 1)]);
    assert!(events.iter().all(|event| event.outcome.is_none()));
}

async fn assert_stopped_worker_lease_expires(
    ctx: &AppContext,
    id: Uuid,
    attempt: i32,
    active: &Value,
) {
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
    let lost = inspect_output(ctx, id).await;
    assert_eq!(lost["worker_availability"], "lease_expired");
    let deadline =
        chrono::DateTime::parse_from_rfc3339(lost["worker_lease_until"].as_str().unwrap()).unwrap();
    assert!(deadline < now);
    assert_eq!(lost["dispatch_target"], active["dispatch_target"]);
    assert_eq!(lost["published_at"], active["published_at"]);
    assert_eq!(lost["attempt"], attempt);
    assert_eq!(lost["state"], "running");
}
