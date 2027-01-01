use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use loco_rs::app::Hooks;
use loco_rs::task::{Tasks, Vars};
use sea_orm::ConnectionTrait;
use sea_orm::{ActiveModelTrait, EntityTrait, IntoActiveModel, Set};
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;
use yorishiro::models::queue_job_lifecycles::Entity;

use crate::tasks::inspect_queue_job::{inspect_output, submit_import};

#[tokio::test]
async fn recovery_task_fails_if_it_cannot_scan_the_outbox() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        ctx.db
            .execute_unprepared(
                "ALTER TABLE queue_job_dispatch_outbox RENAME TO unavailable_dispatch_outbox",
            )
            .await
            .unwrap();

        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        let result = tasks
            .run(&ctx, "recover_worker_dispatches", &Vars::default())
            .await;
        let error = result.expect_err("the command must report a failed scan");
        assert!(error.to_string().contains("queue_job_dispatch_outbox"));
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
        assert_eq!(dispatch.lifecycle_id, id);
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
        let older = (Utc::now() - TimeDelta::minutes(3)).fixed_offset();
        for _ in 0..100 {
            let id = submit_import(&request, &tenant.api_key).await;
            let mut lifecycle = Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .into_active_model();
            lifecycle.enqueue_at = Set(older);
            lifecycle.update(&ctx.db).await.unwrap();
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
        }
        let fresh = submit_import(&request, &tenant.api_key).await;
        let fresh_lifecycle = Entity::find_by_id(fresh)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(older < fresh_lifecycle.enqueue_at);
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
