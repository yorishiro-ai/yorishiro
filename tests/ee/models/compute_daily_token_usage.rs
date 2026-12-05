use chrono::{DateTime, FixedOffset};
use sea_orm::{
    DatabaseConnection, DatabaseTransaction, SqliteTransactionMode, TransactionOptions,
    TransactionTrait,
};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::models::compute_daily_token_usage::{Reservation, reserve, settle};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

async fn admit(
    db: &DatabaseConnection,
    tenant: Uuid,
    chunk: Uuid,
    at: DateTime<FixedOffset>,
) -> Reservation {
    let txn = transaction(db).await;
    let result = reserve(&txn, tenant, chunk, 7, 10, at).await.unwrap();
    txn.commit().await.unwrap();
    result
}

async fn transaction(db: &DatabaseConnection) -> DatabaseTransaction {
    db.begin_with_options(TransactionOptions {
        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
        ..Default::default()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn daily_token_reservations_serialize_and_reset_at_utc_midnight() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default())
            .await
            .tenant_id;
        let db = &ctx.db;
        let before = DateTime::parse_from_rfc3339("2026-12-05T08:59:59+09:00").unwrap();
        let midnight = DateTime::parse_from_rfc3339("2026-12-05T09:00:00+09:00").unwrap();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();

        let (winner, other) = match tokio::join!(
            admit(db, tenant, first, before),
            admit(db, tenant, second, before),
        ) {
            (Reservation::Admitted, Reservation::Exhausted) => (first, second),
            (Reservation::Exhausted, Reservation::Admitted) => (second, first),
            outcomes => panic!("expected one admission: {outcomes:?}"),
        };
        assert_eq!(
            admit(db, tenant, winner, before).await,
            Reservation::Admitted
        );

        let txn = transaction(db).await;
        settle(&txn, tenant, winner).await.unwrap();
        txn.rollback().await.unwrap();
        assert_eq!(
            admit(db, tenant, winner, before).await,
            Reservation::Admitted
        );

        let txn = transaction(db).await;
        settle(&txn, tenant, winner).await.unwrap();
        settle(&txn, tenant, winner).await.unwrap();
        txn.commit().await.unwrap();
        assert_eq!(
            admit(db, tenant, winner, midnight).await,
            Reservation::Settled
        );
        assert_eq!(
            admit(db, tenant, other, before).await,
            Reservation::Exhausted
        );
        let txn = transaction(db).await;
        assert_eq!(
            reserve(&txn, tenant, other, 3, 10, before).await.unwrap(),
            Reservation::Admitted
        );
        txn.rollback().await.unwrap();
        assert_eq!(
            admit(db, tenant, other, midnight).await,
            Reservation::Admitted
        );
        let next_midnight = midnight + chrono::TimeDelta::days(1);
        assert_eq!(
            admit(db, tenant, other, next_midnight).await,
            Reservation::Admitted
        );
        assert_eq!(
            admit(db, tenant, other, midnight).await,
            Reservation::Exhausted
        );
        assert_eq!(
            admit(db, tenant, Uuid::now_v7(), next_midnight).await,
            Reservation::Exhausted
        );
    })
    .await;
}
