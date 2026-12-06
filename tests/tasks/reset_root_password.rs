use loco_rs::task::Vars;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use yorishiro::App;
use yorishiro::models::{access_keys, tenant_memberships, user_users};

use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};

const NEW_PASSWORD: &str = "new-root-password-123";

#[tokio::test]
async fn root_reset_revokes_attributed_keys_and_fences_verified_old_password() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let before = user_users::Entity::find_by_id(tenant.owner_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let old_hash = before.password_hash.clone().unwrap();
        let login = yorishiro::models::tenancy::issue_login_key(
            &ctx.db,
            tenant.owner_id,
            Some(&old_hash),
            None,
        )
        .await
        .unwrap()
        .0;
        let attributed = crate::requests::fixtures::create_key(
            &ctx.db,
            tenant.workspace_id,
            Some(tenant.owner_id),
        )
        .await
        .unwrap();
        let service = crate::requests::fixtures::create_key(&ctx.db, tenant.workspace_id, None)
            .await
            .unwrap();
        user_users::reset_root_password_by_operator(
            &ctx.db,
            tenant.owner_id,
            tenant.owner_id,
            NEW_PASSWORD,
        )
        .await
        .unwrap();
        let after = user_users::Entity::find_by_id(tenant.owner_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(loco_rs::hash::verify_password(
            NEW_PASSWORD,
            after.password_hash.as_deref().unwrap()
        ));
        assert_eq!(after.email, before.email);
        assert_eq!(after.display_name, before.display_name);
        assert_eq!(after.tenant_id, before.tenant_id);
        assert_eq!(after.user_name, before.user_name);
        let _membership = tenant_memberships::Entity::find()
            .filter(
                yorishiro::models::_entities::tenant_memberships::Column::UserId
                    .eq(tenant.owner_id),
            )
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        for id in [login.id, attributed.id] {
            assert!(
                access_keys::Entity::find_by_id(id)
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .unwrap()
                    .revoked_at
                    .is_some()
            );
        }
        assert!(
            access_keys::Entity::find_by_id(service.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .revoked_at
                .is_none()
        );
        assert!(
            yorishiro::models::tenancy::issue_login_key(
                &ctx.db,
                tenant.owner_id,
                Some(&old_hash),
                None
            )
            .await
            .is_err()
        );
        assert!(
            yorishiro::models::tenancy::issue_login_key(
                &ctx.db,
                tenant.owner_id,
                after.password_hash.as_deref(),
                None
            )
            .await
            .is_ok()
        );
    })
    .await;
}

#[tokio::test]
async fn postgres_root_reset_fences_login_waiting_with_verified_old_password() {
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        use sea_orm::{QuerySelect, TransactionTrait};

        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let row_lock = ctx.db.begin().await.unwrap();
        let before = user_users::Entity::find_by_id(tenant.owner_id)
            .lock_exclusive()
            .one(&row_lock)
            .await
            .unwrap()
            .unwrap();
        let fence = format!("tenant-membership:{}", tenant.tenant_id);
        let reset = user_users::reset_root_password_by_operator(
            &ctx.db,
            tenant.owner_id,
            tenant.owner_id,
            NEW_PASSWORD,
        );
        let login_after_reset_locks = async {
            crate::requests::fixtures::wait_for_membership_lock(&ctx.db, &fence, true).await;
            let login = yorishiro::models::tenancy::issue_login_key(
                &ctx.db,
                tenant.owner_id,
                before.password_hash.as_deref(),
                None,
            );
            let release_reset = async {
                crate::requests::fixtures::wait_for_membership_lock(&ctx.db, &fence, false).await;
                row_lock.rollback().await.unwrap();
            };
            let (login, ()) = tokio::join!(login, release_reset);
            assert!(matches!(
                login,
                Err(yorishiro::error::YorishiroError::Unauthenticated)
            ));
        };
        let (reset, ()) = tokio::join!(reset, login_after_reset_locks);
        reset.unwrap();
        let after = user_users::Entity::find_by_id(tenant.owner_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(loco_rs::hash::verify_password(
            NEW_PASSWORD,
            after.password_hash.as_deref().unwrap()
        ));
    })
    .await;
}

#[tokio::test]
async fn root_reset_task_rejects_argv_secrets_and_bad_confirmation_before_stdin() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        let id = uuid::Uuid::new_v4();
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
    })
    .await;
}

#[tokio::test]
async fn root_reset_rolls_back_password_when_key_revocation_fails() {
    if !crate::require_sqlite_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        use sea_orm::ConnectionTrait;
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let before = user_users::Entity::find_by_id(tenant.owner_id).one(&ctx.db).await.unwrap().unwrap();
        let key = crate::requests::fixtures::create_key(
            &ctx.db, tenant.workspace_id, Some(tenant.owner_id),
        ).await.unwrap();
        // Direct write (c): deterministic fault injection failing key revocation.
        ctx.db.execute_unprepared(
            "CREATE TRIGGER fail_reset_revocation BEFORE UPDATE OF revoked_at ON access_keys BEGIN SELECT RAISE(ABORT, 'injected revocation failure'); END",
        ).await.unwrap();
        assert!(user_users::reset_root_password_by_operator(&ctx.db, tenant.owner_id, tenant.owner_id, NEW_PASSWORD).await.is_err());
        assert_eq!(user_users::Entity::find_by_id(tenant.owner_id).one(&ctx.db).await.unwrap().unwrap().password_hash, before.password_hash);
        assert!(access_keys::Entity::find_by_id(key.id).one(&ctx.db).await.unwrap().unwrap().revoked_at.is_none());
    }).await;
}
