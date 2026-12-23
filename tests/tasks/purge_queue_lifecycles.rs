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
