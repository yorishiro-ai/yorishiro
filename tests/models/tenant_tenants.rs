use crate::requests::boot_request_with;
use yorishiro::App;
mod retirement;
use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use sea_orm::TransactionTrait;
use yorishiro::error::YorishiroError;
use yorishiro::models::tenant_tenants::create_tenant;

/// This test is PostgreSQL-only: `lock_for_update` is a no-op on SQLite, so there is nothing to serialize.
#[tokio::test]
async fn create_tenant_serializes_on_its_advisory_lock() {
    if !crate::require_postgres_backend() {
        return;
    }
    // The default pool is too small for a second connection to ever reach the advisory lock.
    boot_request_with::<App, _, _>(
        &[("database.max_connections", 4.into())],
        |_request, ctx| async move {
            let holder = TransactionTrait::begin(&ctx.db).await.unwrap();
            yorishiro::db::lock_for_update(&holder, "create_tenant")
                .await
                .unwrap();

            // A second caller must block behind the held lock, not proceed concurrently.
            let db = ctx.db.clone();
            let blocked = tokio::time::timeout(std::time::Duration::from_millis(500), async move {
                let txn = TransactionTrait::begin(&db).await.unwrap();
                let result = create_tenant(&txn, "blocked-racer", Some(100)).await;
                match &result {
                    Ok(_) => txn.commit().await.unwrap(),
                    Err(_) => txn.rollback().await.unwrap(),
                }
                result
            })
            .await;
            assert!(
                blocked.is_err(),
                "a second create_tenant call must block on the held lock, not proceed: {blocked:?}"
            );

            // Releasing the lock lets the next caller through.
            holder.rollback().await.unwrap();
            let txn = TransactionTrait::begin(&ctx.db).await.unwrap();
            let result = create_tenant(&txn, "unblocked-racer", Some(100)).await;
            assert!(result.is_ok(), "result: {result:?}");
            txn.commit().await.unwrap();
        },
    )
    .await;
}

#[tokio::test]
async fn a_second_tenant_is_refused_on_sqlite_even_with_a_large_max_tenants() {
    if !crate::require_sqlite_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let txn = ctx.db.begin().await.expect("begin tenant creation");
        let err = create_tenant(&txn, "second tenant", Some(1000))
            .await
            .expect_err("a second tenant must be refused on sqlite");
        assert!(
            matches!(err, YorishiroError::Conflict { .. }),
            "expected Conflict, got {err:?}"
        );
        txn.rollback().await.expect("rollback refused tenant");
    })
    .await;
}
