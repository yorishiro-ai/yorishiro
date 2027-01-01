use loco_rs::task::{Task, Vars};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, EntityTrait};
use yorishiro::models::_entities::queue_job_lifecycles;

async fn insert(db: &sea_orm::DatabaseConnection, status: &str, age_days: i64) -> uuid::Uuid {
    let at = (chrono::Utc::now() - chrono::Duration::days(age_days)).fixed_offset();
    // Direct write (a): a real job's terminal timestamps cannot be aged through the queue API.
    queue_job_lifecycles::ActiveModel {
        job_name: Set("purge-test".into()),
        worker_class: Set("shared".into()),
        status: Set(status.into()),
        enqueue_at: Set(at),
        attempt: Set(0),
        created_at: Set(at),
        updated_at: Set(at),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

#[tokio::test]
#[serial_test::serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the environment override remains active until this scope ends"
)]
async fn the_task_deletes_only_finished_records_older_than_the_retention() {
    let guard = crate::EnvGuard::capture(&["YORISHIRO_QUEUE_RETENTION_DAYS"]);
    guard.set("YORISHIRO_QUEUE_RETENTION_DAYS", "30");
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let finished = insert(&ctx.db, "completed", 31).await;
        let recent = insert(&ctx.db, "failed", 29).await;
        let running = insert(&ctx.db, "running", 31).await;
        yorishiro::tasks::purge_queue_lifecycles::PurgeQueueLifecycles
            .run(&ctx, &Vars::default())
            .await
            .unwrap();
        let gone = |id| {
            let db = ctx.db.clone();
            async move {
                queue_job_lifecycles::Entity::find_by_id(id)
                    .one(&db)
                    .await
                    .unwrap()
                    .is_none()
            }
        };
        assert!(gone(finished).await, "a finished record past the retention");
        assert!(!gone(recent).await, "a finished record inside it");
        assert!(!gone(running).await, "a running record");
    })
    .await;
}

#[tokio::test]
async fn nothing_outlives_its_entity_or_job() {
    use serde_json::json;
    use yorishiro::models::_entities::{entity_snapshots, queue_job_dispatch_outbox};
    use yorishiro::models::entity_entities;

    use crate::requests::fixtures::{self, TenantArgs, TestTenant};

    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        fixtures::create_schema(&request, &auth, &fixtures::general_notes()).await;
        let created = fixtures::create_entity(
            &request,
            &auth,
            &json!({"entity_type": "note", "data": {"title": "private"}}),
        )
        .await;
        let id = fixtures::uuid(&created["entity_id"]);
        entity_entities::snapshot(&ctx.db, tenant.workspace_id, id, uuid::Uuid::new_v4())
            .await
            .unwrap();
        let kept = || async {
            entity_snapshots::Entity::find()
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("the snapshot row stays")
        };
        request
            .delete(&format!("/api/entities/{id}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status(axum::http::StatusCode::NO_CONTENT);
        assert_eq!(kept().await.data, json!({}), "a permanent deletion");

        // Rows an earlier release left behind.
        let mut earlier: entity_snapshots::ActiveModel = kept().await.into();
        earlier.data = Set(json!({"title": "private"}));
        earlier.update(&ctx.db).await.unwrap();
        // Direct write (a): no operation leaves a dispatch without its job.
        let orphan = queue_job_dispatch_outbox::ActiveModel {
            id: Set(uuid::Uuid::new_v4()),
            lifecycle_id: Set(uuid::Uuid::new_v4()),
            payload: Set(json!({})),
            worker_name: Set("purge-test".into()),
            ..Default::default()
        }
        .insert(&ctx.db)
        .await
        .unwrap();
        yorishiro::tasks::purge_queue_lifecycles::PurgeQueueLifecycles
            .run(&ctx, &Vars::default())
            .await
            .unwrap();
        assert_eq!(kept().await.data, json!({}), "the scheduled purge");
        assert!(
            queue_job_dispatch_outbox::Entity::find_by_id(orphan.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

#[tokio::test]
#[serial_test::serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "the environment override remains active until this scope ends"
)]
async fn the_task_clears_finished_redis_jobs() {
    use loco_rs::bgworker::JobStatus;

    let guard = crate::EnvGuard::capture(&["YORISHIRO_QUEUE_RETENTION_DAYS"]);
    guard.set("YORISHIRO_QUEUE_RETENTION_DAYS", "0");
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        // The SQL queues apply their own retention.
        if !crate::requests::uses_redis_queue(&ctx) {
            return;
        }
        let queue = ctx.queue_provider.clone().expect("a queue");
        let name = format!("purge-{}", uuid::Uuid::new_v4());
        queue
            .enqueue(name.clone(), None, serde_json::json!({}), None, None)
            .await
            .unwrap();
        queue.cancel_jobs(&name).await.unwrap();
        let directory = tempfile::tempdir().expect("queue dump directory");
        let kept = || async {
            let path = queue
                .dump(directory.path(), Some(&vec![JobStatus::Cancelled]), None)
                .await
                .unwrap();
            std::fs::read_to_string(path).unwrap().contains(&name)
        };
        assert!(kept().await, "the finished job before the purge");
        yorishiro::tasks::purge_queue_lifecycles::PurgeQueueLifecycles
            .run(&ctx, &Vars::default())
            .await
            .unwrap();
        assert!(!kept().await);
    })
    .await;
}
