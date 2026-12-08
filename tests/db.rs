mod migrations;

mod vector_blob_tests {
    use yorishiro::db::sqlite_vec_blob;

    #[test]
    fn blob_is_little_endian_f32_in_order() {
        assert_eq!(
            sqlite_vec_blob(&[1.0, -2.0]),
            [0x00, 0x00, 0x80, 0x3f, 0x00, 0x00, 0x00, 0xc0]
        );
        assert_eq!(sqlite_vec_blob(&[]), [] as [u8; 0]);
    }
}

mod sqlite_pool_tests {
    use yorishiro::db::require_min_sqlite_connections;

    /// An authenticated request holds one connection on its transaction and needs a second for `last_used_at`.
    #[test]
    fn a_sqlite_pool_needs_two_connections() {
        let error = require_min_sqlite_connections(1).unwrap_err();
        assert!(error.contains("at least 2"), "{error}");
        assert!(require_min_sqlite_connections(2).is_ok());
        assert!(require_min_sqlite_connections(100).is_ok());
    }
}

mod advisory_lock_tests {
    use sea_orm::TransactionTrait;
    use yorishiro::db::{lock_for_update, try_lock_for_update};

    use crate::requests::boot_request;

    #[tokio::test]
    async fn sqlite_named_locks_are_noops() {
        if !crate::require_sqlite_backend() {
            return;
        }
        boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
            let key = format!("lock-test-{}", uuid::Uuid::now_v7());
            let first = ctx.db.begin().await.expect("first transaction");
            let second = ctx.db.begin().await.expect("second transaction");
            lock_for_update(&first, &key).await.expect("take the lock");
            assert!(try_lock_for_update(&second, &key).await.expect("try"));
            assert!(
                try_lock_for_update(&second, &format!("{key}-other"))
                    .await
                    .expect("try another key")
            );
            first.commit().await.expect("end first transaction");
            assert!(try_lock_for_update(&second, &key).await.expect("try again"));
            second.rollback().await.expect("rollback");
        })
        .await;
    }

    /// Requests of one tenant overlap while they only evaluate IAM, and a change to the tenant waits for them.
    #[tokio::test]
    async fn postgres_tenant_changes_wait_for_running_evaluations_but_reads_do_not() {
        use axum::http::StatusCode;
        use std::time::{Duration, Instant};

        use crate::requests::fixtures::{TenantArgs, TestTenant};
        use yorishiro::db::lock_tenant_membership_shared;

        if !crate::require_postgres_backend() {
            return;
        }
        boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
            let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            let key = crate::requests::fixtures::issue_tenant_key(
                &ctx,
                tenant.tenant_id,
                tenant.owner_id,
            )
            .await;
            let bearer = format!("Bearer {key}");
            // Stands for another request of the tenant that is evaluating IAM.
            let running = ctx.db.begin().await.expect("running evaluation");
            lock_tenant_membership_shared(&running, tenant.tenant_id)
                .await
                .expect("shared hold");

            let read = tokio::time::timeout(
                Duration::from_secs(10),
                request
                    .get("/api/entities")
                    .add_header("Authorization", &bearer),
            )
            .await
            .expect("a read must not wait for another evaluation");
            read.assert_status_ok();

            let started = Instant::now();
            let ((), change) = tokio::join!(
                async {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    running.rollback().await.expect("end the evaluation");
                },
                request
                    .post("/api/groups")
                    .add_header("Authorization", &bearer)
                    .json(&serde_json::json!({"name": "waits-for-evaluations"})),
            );
            change.assert_status(StatusCode::CREATED);
            assert!(
                started.elapsed() >= Duration::from_millis(1800),
                "a change to the tenant must wait for the running evaluation, took {:?}",
                started.elapsed()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn postgres_named_locks_exclude_until_transaction_end() {
        if !crate::require_postgres_backend() {
            return;
        }
        boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
            let key = format!("lock-test-{}", uuid::Uuid::now_v7());

            let first = ctx.db.begin().await.expect("first transaction");
            let second = ctx.db.begin().await.expect("second transaction");
            lock_for_update(&first, &key).await.expect("take the lock");

            assert!(
                !try_lock_for_update(&second, &key).await.expect("try"),
                "the same key is held by the first transaction"
            );
            assert!(
                try_lock_for_update(&second, &format!("{key}-other"))
                    .await
                    .expect("try another key"),
                "a different key is never blocked"
            );

            first.commit().await.expect("release the lock");
            assert!(
                try_lock_for_update(&second, &key).await.expect("try again"),
                "the lock is free once the first transaction ends"
            );
            second.rollback().await.expect("rollback");
        })
        .await;
    }
}
