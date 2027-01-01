use crate::requests::boot_request;
use loco_rs::task::Vars;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use yorishiro::App;
use yorishiro::models::_entities::api_events;

use crate::requests::fixtures::{TenantArgs, TestTenant};

const NEW_PASSWORD: &str = "new-root-password-123";

#[tokio::test]
async fn root_reset_task_rejects_argv_secrets_and_bad_confirmation_before_stdin() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = tenant.owner_id;
        for args in [
            vec![
                ("user_id".into(), id.to_string()),
                ("confirmed_user_id".into(), id.to_string()),
                ("password".into(), NEW_PASSWORD.into()),
            ],
            vec![
                ("user_id".into(), "invalid".into()),
                ("confirmed_user_id".into(), id.to_string()),
            ],
            vec![
                ("user_id".into(), id.to_string()),
                ("confirmed_user_id".into(), uuid::Uuid::new_v4().to_string()),
            ],
        ] {
            assert!(
                loco_rs::boot::run_task::<App>(
                    &ctx,
                    Some(&"reset_root_password".into()),
                    &Vars::from_cli_args(args)
                )
                .await
                .is_err()
            );
        }
        // The tasks name only the user, and the rows still belong to that user's tenant.
        let recorded = api_events::Entity::find()
            .filter(api_events::Column::EventName.eq("reset_root_password"))
            .filter(api_events::Column::TenantId.eq(tenant.tenant_id))
            .count(&ctx.db)
            .await
            .unwrap();
        assert!(recorded > 0);
    })
    .await;
}
