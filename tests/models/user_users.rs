use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use yorishiro::App;
use yorishiro::models::{access_keys, tenant_memberships, user_users};

const NEW_PASSWORD: &str = "new-root-password-123";

#[tokio::test]
async fn root_reset_keeps_issued_keys_and_fences_verified_old_password() {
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
        assert_eq!(after.resource_tags, before.resource_tags);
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
                    .is_none()
            );
        }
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
async fn root_reset_gives_a_passwordless_root_its_first_password() {
    use sea_orm::{ActiveModelTrait, ActiveValue::Set};

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        // Direct write (c): an SSO root has no password, and no community operation creates one.
        user_users::ActiveModel {
            id: Set(tenant.owner_id),
            password_hash: Set(None),
            oauth_provider: Set(Some("google".into())),
            oauth_subject_id: Set(Some("sso-root".into())),
            ..Default::default()
        }
        .update(&ctx.db)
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
        request
            .post("/auth/root/login")
            .json(&serde_json::json!({"email":after.email,"password":NEW_PASSWORD}))
            .await
            .assert_status_ok();
    })
    .await;
}

/// Emails are stored and looked up trimmed and lowercased.
#[tokio::test]
async fn emails_are_normalized_and_malformed_ones_are_refused() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let create = |email: &'static str| {
            user_users::create_user(&ctx.db, email, "hunter2-hunter2", serde_json::json!({}))
        };
        for email in [
            "",
            "   ",
            "name",
            "@example.com",
            "name@",
            "a b@example.com",
            "a@b@c",
        ] {
            assert!(create(email).await.is_err(), "{email:?}");
        }
        let user = create("  Mixed.Case@Example.COM ").await.unwrap();
        assert_eq!(user.email.as_deref(), Some("mixed.case@example.com"));
        assert!(create("MIXED.CASE@example.com").await.is_err());
        // Refused for the missing membership, not for the spelling.
        request
            .post("/auth/root/login")
            .json(
                &serde_json::json!({"email":"Mixed.Case@example.com","password":"hunter2-hunter2"}),
            )
            .await
            .assert_status(axum::http::StatusCode::FORBIDDEN);
    })
    .await;
}
