use loco_rs::app::Hooks;
use loco_rs::task::{Tasks, Vars};
use sea_orm::ConnectionTrait;

#[tokio::test]
async fn recovery_task_fails_if_it_cannot_scan_the_outbox() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        ctx.db
            .execute_unprepared(
                "ALTER TABLE queue_job_dispatch_outbox RENAME TO unavailable_dispatch_outbox",
            )
            .await
            .unwrap();

        let mut tasks = Tasks::default();
        yorishiro::App::register_tasks(&mut tasks);
        let result = tasks
            .run(&ctx, "recover_worker_dispatches", &Vars::default())
            .await;
        let error = result.expect_err("the command must report a failed scan");
        assert!(error.to_string().contains("queue_job_dispatch_outbox"));
    })
    .await;
}
