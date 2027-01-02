use loco_rs::task::Vars;
use sea_orm::EntityTrait;
use yorishiro::App;
use yorishiro::models::user_users;

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

async fn delete(
    ctx: &loco_rs::app::AppContext,
    id: uuid::Uuid,
    confirmation: uuid::Uuid,
) -> loco_rs::Result<()> {
    loco_rs::boot::run_task::<App>(
        ctx,
        Some(&"delete_user".to_owned()),
        &Vars::from_cli_args(vec![
            ("user_id".into(), id.to_string()),
            ("confirmed_user_id".into(), confirmation.to_string()),
        ]),
    )
    .await
}

#[tokio::test]
async fn operator_user_deletion_requires_confirmation_and_refuses_a_tenant_root() {
    use yorishiro::models::_entities::tenant_tenants;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        assert!(
            delete(&ctx, tenant.owner_id, uuid::Uuid::new_v4())
                .await
                .is_err()
        );
        assert!(
            delete(&ctx, tenant.owner_id, tenant.owner_id)
                .await
                .is_err()
        );
        assert!(
            user_users::Entity::find_by_id(tenant.owner_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_some()
        );
        let kept = tenant_tenants::Entity::find_by_id(tenant.tenant_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.delete_scheduled_at, None);

        let orphan = user_users::create_user(
            &ctx.db,
            &crate::requests::fixtures::unique_email("orphan"),
            "hunter2-hunter2",
            serde_json::json!({}),
        )
        .await
        .unwrap();
        delete(&ctx, orphan.id, orphan.id).await.unwrap();
        assert!(
            user_users::Entity::find_by_id(orphan.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

/// Nothing schedules a deletion any more; tenants scheduled before are still reaped.
#[tokio::test]
async fn a_scheduled_tenant_is_reaped_once_the_deadline_passes() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};
    use yorishiro::models::tenant_tenants::{self, retirement};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        // Direct write (c): no operation schedules a deletion.
        tenant_tenants::ActiveModel {
            id: Set(tenant.tenant_id),
            delete_scheduled_at: Set(Some(
                (chrono::Utc::now() + chrono::Duration::days(7)).fixed_offset(),
            )),
            ..Default::default()
        }
        .update(&ctx.db)
        .await
        .unwrap();
        assert_eq!(
            retirement::reap_due(&ctx.db, chrono::Utc::now())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            retirement::reap_due(&ctx.db, chrono::Utc::now() + chrono::Duration::days(8))
                .await
                .unwrap(),
            1
        );
        assert!(
            user_users::Entity::find_by_id(tenant.owner_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}
