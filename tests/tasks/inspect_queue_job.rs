use axum::http::StatusCode;
use loco_rs::task::Vars;
use sea_orm::EntityTrait;
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::queue_job_dispatch_outbox;
use yorishiro::models::queue_job_lifecycles::{Enqueue, Entity};
use yorishiro::workers::embedding_sync::WorkerClass;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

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
        loco_rs::boot::run_task::<App>(&ctx, Some(&name), &vars)
            .await
            .unwrap();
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
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .text("")
            .await;
        accepted.assert_status(StatusCode::ACCEPTED);
        let id: Uuid = accepted.json::<Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let status_path = format!("/api/import-jobs/{id}");
        let task = "inspect_queue_job".to_owned();
        let vars = Vars::from_cli_args(vec![("job_id".into(), id.to_string())]);
        loco_rs::boot::run_task::<App>(&ctx, Some(&task), &vars)
            .await
            .unwrap();
        let queued = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.first_admitted_at, None);

        crate::requests::jobs::finish_via_api(&request, &ctx, id, &tenant.api_key, &status_path)
            .await;
        loco_rs::boot::run_task::<App>(&ctx, Some(&task), &vars)
            .await
            .unwrap();
        let completed = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.first_admitted_at, completed.admitted_at);
        assert!(completed.first_admitted_at.unwrap() >= queued.enqueue_at);
    })
    .await;
}
