use std::sync::{Arc, Mutex};

use crate::requests::boot_request;
use loco_rs::app::Hooks;
use loco_rs::task::{Tasks, Vars};
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};
use yorishiro::App;
use yorishiro::models::_entities::api_events;

fn maintenance(mode: &str) -> Vars {
    Vars::from_args(vec![format!("mode:{mode}")])
}

#[tokio::test]
async fn the_trail_names_the_maintenance_mode_that_was_set() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        tasks
            .run(&ctx, "maintenance", &maintenance("read_only"))
            .await
            .unwrap();
        let row = api_events::Entity::find()
            .filter(api_events::Column::EventName.eq("maintenance"))
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            row.request_parameters,
            serde_json::json!({"mode": "read_only"})
        );
    })
    .await;
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The task's own error is what the caller gets, so a lost audit record shows only in the log.
#[tokio::test]
async fn a_failed_task_logs_that_its_record_was_lost() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        ctx.db
            .execute_unprepared("DROP TABLE api_events")
            .await
            .unwrap();
        let log = Log::default();
        let writer = log.clone();
        let guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .finish(),
        );
        let error = tasks
            .run(
                &ctx,
                "read_audit_events",
                &Vars::from_args(vec!["tenant_id:bogus".into()]),
            )
            .await
            .unwrap_err();
        drop(guard);
        assert!(
            format!("{error:?}").contains("tenant_id is a UUID or none"),
            "{error:?}"
        );
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("the task run could not be recorded"), "{log}");
    })
    .await;
}
