use crate::requests::boot_request;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use yorishiro::App;
use yorishiro::edition::ee::models::user_users::find_or_create;
use yorishiro::models::_entities::{user_users, workspace_workspaces};

/// A new identity at the tenant cap is refused without leaving a user row behind.
#[tokio::test]
async fn find_or_create_refuses_a_new_tenant_past_the_cap() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;

        for max_tenants in [Some(1), None] {
            if max_tenants.is_none() && crate::require_postgres_backend() {
                continue;
            }
            let result = find_or_create(
                &ctx.db,
                "oidc",
                "a-brand-new-subject",
                Some("newcomer@example.com"),
                None,
                max_tenants,
            )
            .await;
            match result {
                Err(yorishiro::YorishiroError::Conflict { message }) => {
                    assert!(
                        message.contains("tenant limit"),
                        "wrong Conflict message: {message}"
                    );
                }
                _ => panic!(
                    "a new identity past the cap must be refused with Conflict naming the \
                 tenant limit"
                ),
            }
            assert!(
                user_users::Entity::find()
                    .filter(user_users::Column::Email.eq("newcomer@example.com"))
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    })
    .await;
}

#[tokio::test]
async fn first_oauth_login_creates_a_tenant_root_without_a_workspace() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        let user_id = find_or_create(
            &ctx.db,
            "oidc",
            "a-first-login-subject",
            Some("firstlogin@example.com"),
            None,
            Some(1),
        )
        .await
        .expect("first login provisioning");

        let returning_user_id = find_or_create(
            &ctx.db,
            "oidc",
            "a-first-login-subject",
            None,
            None,
            Some(1),
        )
        .await
        .expect("returning login at the tenant cap");
        assert_eq!(returning_user_id, user_id);

        let (_, tenant_id) =
            yorishiro::models::tenancy::issue_login_key(&ctx.db, user_id, None, None)
                .await
                .expect("first login can issue a tenant key without a workspace");
        let root = yorishiro::models::iam_tenant_roots::Entity::find_by_id(tenant_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .expect("OAuth tenant root");
        assert_eq!(root.user_id, user_id);
        assert_eq!(
            workspace_workspaces::Entity::find()
                .filter(workspace_workspaces::Column::TenantId.eq(tenant_id))
                .count(&ctx.db)
                .await
                .unwrap(),
            0
        );
    })
    .await;
}

#[tokio::test]
async fn a_row_without_an_issuer_is_adopted_only_by_the_same_email() {
    boot_request::<App, _, _>(|_request, ctx| async move {
        // A tenant cap of one turns "not adopted, so provision anew" into an error.
        let sign_in =
            |issuer, email| find_or_create(&ctx.db, issuer, "shared-subject", email, None, Some(1));
        let old = sign_in("oidc", Some("owner@example.com"))
            .await
            .expect("a row as written before issuers were stored");
        let issuer = "https://issuer.example";
        assert!(sign_in(issuer, None).await.is_err());
        assert!(sign_in(issuer, Some("other@example.com")).await.is_err());
        let adopted = sign_in(issuer, Some("Owner@Example.com")).await.unwrap();
        assert_eq!(adopted, old);
    })
    .await;
}
