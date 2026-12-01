use yorishiro::workers::embedding_sync::WorkerClass;

use yorishiro::workers::queue::*;

#[tokio::test]
async fn the_installed_policy_decides_and_a_missing_one_refuses() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let fixture = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let mut expected = Vec::new();
        for class in [
            WorkerClass::TenantPrivate,
            WorkerClass::Official,
            WorkerClass::Shared,
        ] {
            expected.push((
                class,
                concurrency_for(&ctx, fixture.workspace_id, class)
                    .await
                    .unwrap(),
            ));
        }
        let installed = ctx
            .shared_store
            .remove::<std::sync::Arc<dyn QueuePolicy>>()
            .expect("boot installs the edition's production policy");

        let refused = concurrency_for(&ctx, fixture.workspace_id, WorkerClass::Shared).await;
        assert!(refused.is_err_and(|error| error.contains("no policy is installed")));

        ctx.shared_store.insert(installed);
        for (class, expected) in expected {
            let policy = concurrency_for(&ctx, fixture.workspace_id, class)
                .await
                .unwrap();
            assert_eq!((policy.plan, policy.limit), (expected.plan, expected.limit));
        }
    })
    .await;
}

#[test]
fn each_class_is_admitted_at_its_own_band_without_borrowing_another_classs_capacity() {
    assert!(priority(WorkerClass::TenantPrivate) > priority(WorkerClass::Official));
    assert!(priority(WorkerClass::Official) > priority(WorkerClass::Shared));
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn unlicensed_policy_bypasses_plan_and_workspace_resolution() {
    use std::sync::Arc;
    use yorishiro::edition::ee::controllers::middleware::edition::LicenceState;

    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
        let _ = ctx.shared_store.remove::<Arc<LicenceState>>();
        for class in [
            WorkerClass::Shared,
            WorkerClass::Official,
            WorkerClass::TenantPrivate,
        ] {
            let policy = concurrency_for(&ctx, uuid::Uuid::new_v4(), class)
                .await
                .unwrap();
            assert_eq!(policy.plan, "community");
            assert_eq!(policy.limit, None);
        }
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn disabled_policy_bypasses_resolution_even_with_valid_licence() {
    let overrides = [("initializers.plan_policy_enabled", "false".into())];
    crate::requests::boot_request_with::<yorishiro::App, _, _>(
        &overrides,
        |_request, ctx| async move {
            crate::requests::fixtures::install_licence(&ctx, "pro");
            let policy = concurrency_for(&ctx, uuid::Uuid::new_v4(), WorkerClass::Official)
                .await
                .unwrap();
            assert_eq!(policy.plan, "community");
            assert_eq!(policy.limit, None);
        },
    )
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn billing_plan_defaults_to_free_while_checkout_is_pending() {
    use crate::requests::fixtures::{TenantArgs, TestTenant, install_licence};
    use yorishiro::edition::ee::models::tenant_billing;

    let overrides = [("initializers.plan_policy_enabled", "true".into())];
    crate::requests::boot_request_with::<yorishiro::App, _, _>(
        &overrides,
        |request, ctx| async move {
            let fixture = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
            // Keep plan policy enabled while exercising the billing fallback.
            install_licence(&ctx, "unrecognized");
            let resolve = || concurrency_for(&ctx, fixture.workspace_id, WorkerClass::Official);
            assert_eq!(resolve().await.unwrap().plan, "free");

            tenant_billing::link_stripe_customer(&ctx.db, fixture.tenant_id, "cus_pending")
                .await
                .unwrap();
            assert_eq!(resolve().await.unwrap().plan, "free");

            tenant_billing::set_plan(&ctx.db, fixture.tenant_id, "pro")
                .await
                .unwrap();
            assert_eq!(resolve().await.unwrap().plan, "pro");

            tenant_billing::set_plan(&ctx.db, fixture.tenant_id, "unrecognized")
                .await
                .unwrap();
            assert!(
                resolve()
                    .await
                    .is_err_and(|error| error.contains("unknown plan value"))
            );

            install_licence(&ctx, "team");
            assert_eq!(resolve().await.unwrap().plan, "team");
        },
    )
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn enabled_policy_rechecks_licence_before_each_admission() {
    use std::sync::Arc;
    use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};

    let overrides = [("initializers.plan_policy_enabled", "true".into())];
    crate::requests::boot_request_with::<yorishiro::App, _, _>(
        &overrides,
        |request, ctx| async move {
            let fixture = crate::requests::fixtures::TestTenant::create(
                &request,
                &ctx,
                crate::requests::fixtures::TenantArgs::default(),
            )
            .await;
            let now = chrono::Utc::now().timestamp();
            crate::requests::fixtures::install_licence(&ctx, "pro");
            let active = concurrency_for(&ctx, fixture.workspace_id, WorkerClass::Official)
                .await
                .unwrap();
            assert_eq!(active.plan, "pro");
            assert!(active.limit.is_some());

            ctx.shared_store
                .insert(Arc::new(LicenceState::licensed(LicenceClaims {
                    sub: "queue-policy".into(),
                    plan: "pro".into(),
                    exp: now - 1,
                })));
            let expired = concurrency_for(&ctx, uuid::Uuid::new_v4(), WorkerClass::Official)
                .await
                .unwrap();
            assert_eq!(expired.plan, "community");
            assert_eq!(expired.limit, None);

            ctx.shared_store.insert(Arc::new(LicenceState::default()));
            let absent = concurrency_for(&ctx, uuid::Uuid::new_v4(), WorkerClass::Official)
                .await
                .unwrap();
            assert_eq!(absent.plan, "community");
            assert_eq!(absent.limit, None);
        },
    )
    .await;
}
