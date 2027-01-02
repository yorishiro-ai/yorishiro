mod cutover_drain_status;
mod cutover_entities;
pub(crate) mod delete_tenant;
mod delete_user;
pub(crate) mod disable_tenant;
mod enable_tenant;
mod inspect_legacy_keys;
pub(crate) mod inspect_queue_job;
pub(crate) mod inspect_tenant_retirement;
mod maintenance;
mod purge_audit_events;
mod purge_oauth_clients;
mod purge_queue_lifecycles;
mod recover_worker_dispatches;
mod reindex_scheduler;
mod reset_root_password;
pub(crate) mod resync_embeddings;
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use loco_rs::task::Vars;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use yorishiro::models::api_events;
mod read_audit_events;

/// A task is attributed by the workspace it was given, so its trail row names where it ran.
#[tokio::test]
async fn a_workspace_task_row_names_its_workspace_and_tenant() {
    use loco_rs::app::Hooks;
    use loco_rs::task::{Tasks, Vars};
    use yorishiro::App;
    use yorishiro::models::_entities::api_events;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        // A conflicting tenant_id must not override the tenant that owns the workspace.
        for tenant_id in [None, Some(uuid::Uuid::new_v4())] {
            let mut args = vec![format!("workspace_id:{}", tenant.workspace_id)];
            if let Some(tenant_id) = tenant_id {
                args.push(format!("tenant_id:{tenant_id}"));
            }
            tasks
                .run(&ctx, "resync_embeddings", &Vars::from_args(args))
                .await
                .unwrap();
        }
        let rows = api_events::Entity::find()
            .filter(api_events::Column::Transport.eq("task"))
            .filter(api_events::Column::EventName.eq("resync_embeddings"))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 4, "a writing run is recorded before and after");
        for row in rows {
            assert_eq!(row.tenant_id, Some(tenant.tenant_id));
            assert_eq!(row.workspace_id, Some(tenant.workspace_id));
        }
    })
    .await;
}

#[tokio::test]
async fn a_registered_task_run_leaves_one_row_in_the_trail() {
    use loco_rs::app::Hooks;
    use loco_rs::task::Tasks;
    use sea_orm::{ColumnTrait, QueryFilter};
    boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let mut tasks = Tasks::default();
        yorishiro::App::register_tasks(&mut tasks);
        tasks
            .run(&ctx, "purge_audit_events", &Vars::default())
            .await
            .unwrap();
        let args = Vars::from_args(vec!["tenant_id:none".into()]);
        tasks.run(&ctx, "read_audit_events", &args).await.unwrap();
        let rows = api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::Transport.eq("task"))
            .all(&ctx.db)
            .await
            .unwrap();
        let find = |name: &str| {
            rows.iter()
                .find(|row| row.event_name == name && row.phase == "completed")
                .unwrap()
        };
        assert!(
            rows.iter()
                .any(|row| row.event_name == "purge_audit_events" && row.phase == "started")
        );
        assert!(
            !rows
                .iter()
                .any(|row| row.event_name == "read_audit_events" && row.phase == "started")
        );
        let purge = find("purge_audit_events");
        assert_eq!(purge.identity_type, "service");
        assert_eq!(
            purge.caller.as_deref(),
            Some("yrn:yorishiro:service/purge_audit_events")
        );
        assert_eq!(purge.outcome.as_deref(), Some("success"));
        let status = find("read_audit_events");
        assert_eq!(status.identity_type, "operator");
        assert!(status.read_only);
    })
    .await;
}

#[tokio::test]
async fn a_task_run_records_the_tenant_and_uuid_arguments_it_was_given() {
    use loco_rs::app::Hooks;
    use loco_rs::task::Tasks;
    use sea_orm::{ColumnTrait, QueryFilter};
    boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let mut tasks = Tasks::default();
        yorishiro::App::register_tasks(&mut tasks);
        let tenant = uuid::Uuid::now_v7();
        let args = Vars::from_args(vec![format!("tenant_id:{tenant}"), "limit:5".into()]);
        tasks.run(&ctx, "read_audit_events", &args).await.unwrap();
        let row = api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::Transport.eq("task"))
            .filter(
                yorishiro::models::_entities::api_events::Column::EventName.eq("read_audit_events"),
            )
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.tenant_id, Some(tenant));
        assert_eq!(
            row.request_parameters,
            serde_json::json!({"tenant_id": tenant.to_string()})
        );
    })
    .await;
}
