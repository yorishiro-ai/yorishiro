use axum::http::StatusCode;
use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter, TransactionTrait};
use yorishiro::{App, models::access_keys};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

#[tokio::test]
async fn concurrent_issuance_respects_the_two_key_limit() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let user =
            crate::requests::fixtures::create_iam_administrator(&request, &ctx, tenant.tenant_id)
                .await;
        let key = crate::requests::fixtures::issue_tenant_key(&ctx, tenant.tenant_id, user).await;
        let issue = |name| {
            request
                .post("/api/access-keys")
                .add_header("Authorization", format!("Bearer {key}"))
                .json(&serde_json::json!({"resource_tags":{"Name":name}}))
        };
        issue("existing").await.assert_status(StatusCode::CREATED);
        let (left, right) = tokio::join!(issue("left"), issue("right"));
        let mut statuses = [left.status_code(), right.status_code()];
        statuses.sort_unstable();
        assert_eq!(statuses, [StatusCode::CREATED, StatusCode::FORBIDDEN]);
    })
    .await;
}

#[tokio::test]
async fn tenant_key_issuance_rechecks_authority_after_waiting_for_policy_detachment() {
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let admin = crate::requests::fixtures::create_member(
            &request,
            &ctx,
            tenant.tenant_id,
            "issuing-admin",
        )
        .await;
        crate::requests::fixtures::attach_managed_policy(
            &request,
            &ctx,
            tenant.tenant_id,
            admin.id,
            "AdministratorAccess",
        )
        .await;
        let issuer = crate::requests::fixtures::try_issue_login(&ctx.db, tenant.tenant_id, Some(admin.id)).await.unwrap();
        let txn = ctx.db.begin().await.unwrap();
        let fence = format!("tenant-membership:{}", tenant.tenant_id);
        yorishiro::db::lock_for_update(&txn, &fence).await.unwrap();
        let issue = async {
            request.post("/api/access-keys")
                .add_header("Authorization", format!("Bearer {}", issuer.plaintext))
                .json(&serde_json::json!({"resource_tags":{"Name":"must-not-exist"}})).await
        };
        let demote = async {
            // Observe the real fence wait rather than guessing how long the HTTP request needs.
            crate::requests::jobs::wait_until("issuance to wait on the membership fence", std::time::Duration::from_secs(20), || async {
                let row = ctx.db.query_one_raw(sea_orm::Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND classid::bigint = ((hashtextextended($1, 0) >> 32) & 4294967295) AND objid::bigint = (hashtextextended($1, 0) & 4294967295)) AS waiting",
                    [fence.clone().into()],
                )).await.unwrap().unwrap();
                row.try_get::<bool>("", "waiting").unwrap().then_some(())
            }).await;
            // Direct write (c): the demotion runs inside the transaction holding the fence, which a handler cannot be paused on.
            yorishiro::models::_entities::iam_user_policy_attachments::Entity::delete_many()
                .filter(yorishiro::models::_entities::iam_user_policy_attachments::Column::UserId.eq(admin.id))
                .exec(&txn).await.unwrap();
            txn.commit().await.unwrap();
        };
        let (response, ()) = tokio::join!(issue, demote);
        response.assert_status(StatusCode::FORBIDDEN);
        assert!(access_keys::Entity::find()
            .filter(yorishiro::models::_entities::access_keys::Column::UserId.eq(admin.id))
            .filter(yorishiro::models::_entities::access_keys::Column::Kind.eq(access_keys::CredentialKind::LongTerm.as_db_str()))
            .one(&ctx.db).await.unwrap().is_none());
    }).await;
}
