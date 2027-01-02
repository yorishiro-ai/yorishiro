//! Dispatch: target-scoped draining, the outbox relay, concurrency keys and limits, and recovery of stalled work.

use std::time::Duration;

use crate::requests::boot_request_with;
#[cfg(feature = "enterprise")]
use crate::requests::close_app_pools;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use crate::tasks::inspect_queue_job::{cli_config, inspect_output, submit_import};
#[cfg(feature = "enterprise")]
use chrono::TimeZone;
use chrono::Utc;
use futures::FutureExt;
use loco_rs::app::AppContext;
use loco_rs::app::Hooks;
#[cfg(feature = "enterprise")]
use loco_rs::bgworker::sqlt;
use loco_rs::bgworker::{BackgroundWorker, Job, JobStatus};
#[cfg(feature = "enterprise")]
use loco_rs::boot;
#[cfg(feature = "enterprise")]
use loco_rs::boot::BootResult;
use loco_rs::config::QueueConfig;
#[cfg(feature = "enterprise")]
use loco_rs::environment::Environment;
#[cfg(feature = "enterprise")]
use loco_rs::prelude::*;
#[cfg(feature = "enterprise")]
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};
use sea_orm::{EntityTrait, TransactionTrait};
use serde_json::Value;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::queue_job_lifecycles::Entity;
#[cfg(feature = "enterprise")]
use yorishiro::workers::embedding_sync;
#[cfg(feature = "enterprise")]
use yorishiro::workers::embedding_sync::{EmbeddingSyncArgs, WorkerClass};
use yorishiro::workers::query_embedding::{QueryEmbeddingArgs, QueryEmbeddingWorker};
use yorishiro::workers::target::WorkerTarget;

#[tokio::test]
async fn a_target_drains_its_own_jobs_behind_a_backlog_of_another_target() {
    crate::requests::boot_request::<App, _, _>(|_request, ctx| async move {
        let QueueConfig::Redis(config) = ctx.config.queue.as_ref().unwrap() else {
            return;
        };
        let producer = ctx.queue_provider.as_ref().unwrap();
        let payload = serde_json::to_value(QueryEmbeddingArgs {
            request_id: Uuid::now_v7(),
            workspace_id: Uuid::now_v7(),
            correlation_id: None,
            invoked_by: None,
        })
        .unwrap();
        let backlog = producer
            .enqueue_batch(
                QueryEmbeddingWorker::class_name(),
                Some(WorkerTarget::Official.queue()),
                (0..1100).map(|_| (payload.clone(), Some(200))).collect(),
                Some(vec![WorkerTarget::Official.tag()]),
            )
            .await
            .unwrap();
        assert_eq!(backlog.len(), 1100);
        let shared = producer
            .enqueue(
                QueryEmbeddingWorker::class_name(),
                Some(WorkerTarget::Shared.queue()),
                payload,
                Some(vec![WorkerTarget::Shared.tag()]),
                Some(100),
            )
            .await
            .unwrap()
            .unwrap();
        let client = redis::Client::open(config.uri.clone()).unwrap();
        let observer = client.get_multiplexed_async_connection().await.unwrap();
        let keys: Vec<_> = backlog
            .iter()
            .chain(std::iter::once(&shared))
            .map(|id| format!("job:{id}"))
            .collect();
        {
            let target = WorkerTarget::Shared;
            let mut worker_ctx = ctx.clone();
            let queue = crate::requests::jobs::target_queue(&mut worker_ctx, target).await;
            let running = queue.clone();
            let worker = tokio::spawn(async move { running.run(vec![target.tag()]).await });
            let outcome = std::panic::AssertUnwindSafe(async {
                crate::requests::jobs::wait_until(
                    "the shared target to complete independently of the official backlog",
                    Duration::from_secs(10),
                    || async {
                        let mut observer = observer.clone();
                        // Observe only this case's deliveries, not every retained job in the shared deployment.
                        let records: Vec<String> = redis::cmd("MGET")
                            .arg(&keys)
                            .query_async(&mut observer)
                            .await
                            .unwrap();
                        let jobs: Vec<Job> = records
                            .iter()
                            .map(|record| serde_json::from_str(record).unwrap())
                            .collect();
                        let shared_job = jobs.iter().find(|job| job.id == shared).unwrap();
                        assert_ne!(shared_job.status, JobStatus::Failed, "{}", shared_job.data);
                        if shared_job.status == JobStatus::Completed {
                            assert!(backlog.iter().all(|id| {
                                jobs.iter()
                                    .any(|job| job.id == *id && job.status == JobStatus::Queued)
                            }));
                            return Some(());
                        }
                        None
                    },
                )
                .await;
            })
            .catch_unwind()
            .await;
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            match outcome {
                Ok(()) => {}
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
        }
    })
    .await;
}

#[cfg(feature = "enterprise")]
/// Boots a permitted SQLite/SQLite pair with separate temporary files and returns a pool onto the queue file.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn with_sqlite_queue<F, Fut>(test: F)
where
    F: FnOnce(AppContext, sea_orm::sqlx::SqlitePool, Uuid) -> Fut,
    Fut: Future<Output = ()>,
{
    let dir = tempfile::tempdir().expect("tempdir");
    let queue_path = dir.path().join("queue.sqlite3");
    let queue_uri = format!("sqlite://{}?mode=rwc", queue_path.display());

    let mut boot: Option<BootResult> = None;
    let mut queue_pool: Option<sea_orm::sqlx::SqlitePool> = None;

    let result = std::panic::AssertUnwindSafe(async {
        let database_uri = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("app.sqlite3").display()
        );
        let mut config = crate::sqlite_fixture_config(&database_uri);
        let Some(QueueConfig::Sqlite(queue)) = config.queue.as_mut() else {
            panic!("SQLite fixture must configure a SQLite queue");
        };
        queue.uri = queue_uri.clone();
        queue.dangerously_flush = false;

        let boot_res = App::boot(boot::StartMode::ServerOnly, &Environment::Test, config)
            .await
            .expect("boot with a sqlite queue");
        boot = Some(boot_res);
        let boot_res = boot.as_ref().expect("boot result");
        let pool = sea_orm::sqlx::SqlitePool::connect(&queue_uri)
            .await
            .expect("connect to the queue file");
        queue_pool = Some(pool.clone());

        let request = loco_rs::TestServer::new(
            boot_res
                .router
                .clone()
                .expect("booted router")
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .expect("build queue test server");
        let tenant =
            TestTenant::create(&request, &boot_res.app_context, TenantArgs::default()).await;
        test(
            boot_res.app_context.clone(),
            pool.clone(),
            tenant.workspace_id,
        )
        .await;
    })
    .catch_unwind()
    .await;

    if let Some(b) = &boot {
        App::on_shutdown(&b.app_context).await;
        if let Some(ref queue) = b.app_context.queue_provider {
            let _ = queue.shutdown();
        }
        close_app_pools(&b.app_context).await;
    }
    if let Some(pool) = queue_pool {
        pool.close().await;
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[cfg(feature = "enterprise")]
fn args_for(class: WorkerClass, workspace_id: Uuid) -> EmbeddingSyncArgs {
    EmbeddingSyncArgs {
        lifecycle_id: None,
        workspace_id,
        entity_id: Uuid::now_v7(),
        worker_class: class,
    }
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn accepted_enqueue_with_failed_provider_id_record_keeps_the_outbox_row() {
    if !crate::require_sqlite_backend() {
        return;
    }
    with_sqlite_queue(|ctx, pool, workspace_id| async move {
        // Direct write (c): deterministic fault injection failing the provider ID write after the provider accepted the job.
        ctx.db
            .execute_unprepared(
                "CREATE TRIGGER fail_provider_job_id BEFORE UPDATE OF provider_job_id ON queue_job_lifecycles \
                 WHEN NEW.provider_job_id IS NOT NULL BEGIN \
                 SELECT RAISE(FAIL, 'test provider ID write failure'); END",
            )
            .await
            .expect("install temporary provider ID trigger");

        embedding_sync::enqueue_for_class(&ctx, args_for(WorkerClass::Shared, workspace_id))
            .await
            .expect("dispatch reports the provider acceptance");
        assert!(
            sqlt::get_jobs(&pool, None, None)
                .await
                .expect("queue remains untouched before the relay runs")
                .is_empty(),
            "the producer does not publish directly"
        );
        yorishiro::workers::dispatch::recover_pending(&ctx)
            .await
            .expect("recover pending dispatches");

        let jobs = sqlt::get_jobs(&pool, None, None).await.expect("read queue");
        assert_eq!(jobs.len(), 1, "provider accepted one queue message");
        let lifecycle = Entity::find()
            .one(&ctx.db)
            .await
            .expect("read lifecycle")
            .expect("lifecycle was recorded before enqueue");
        assert_eq!(lifecycle.status, "queued");
        assert_eq!(lifecycle.provider_job_id, None);
        let outbox = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(
            lifecycle.id,
        )
        .one(&ctx.db)
        .await
        .expect("read outbox")
        .expect("outbox remains after failed correlation write");
        assert!(
            yorishiro::models::queue_job_dispatch_outbox::due_ids(&ctx.db)
                .await
                .expect("read cooldown-filtered outbox")
                .is_empty(),
            "the dispatch cooldown temporarily hides the accepted job"
        );
        let expired = Utc.timestamp_opt(1_000, 0).unwrap().fixed_offset();
        let mut outbox = outbox.into_active_model();
        outbox.last_attempt_at = Set(Some(expired));
        let outbox = outbox.update(&ctx.db).await.expect("age attempt timestamp");
        assert!(
            yorishiro::models::queue_job_dispatch_outbox::due_ids(&ctx.db)
                .await
                .expect("read outbox while the lease remains active")
                .is_empty(),
            "an active lease prevents recovery after the cooldown"
        );

        let mut outbox = outbox.into_active_model();
        outbox.claim_until = Set(Some(expired));
        let outbox = outbox.update(&ctx.db).await.expect("expire the claim lease");
        let due = yorishiro::models::queue_job_dispatch_outbox::due_ids(&ctx.db)
            .await
            .expect("read recovered outbox");
        assert_eq!(due, [lifecycle.id], "the accepted dispatch becomes eligible again");
        assert_eq!(outbox.payload, jobs[0].data);
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn relay_republishes_an_expired_attempt_after_delivery_is_lost() {
    use yorishiro::models::queue_job_lifecycles::{Admission, Entity, LifecycleStatus};
    use yorishiro::workers::dispatch::recover_pending;

    if !crate::require_sqlite_backend() {
        return;
    }
    with_sqlite_queue(|ctx, pool, workspace_id| async move {
        embedding_sync::enqueue_for_class(&ctx, args_for(WorkerClass::Shared, workspace_id))
            .await
            .unwrap();
        recover_pending(&ctx).await.unwrap();
        let first = sqlt::get_jobs(&pool, None, None).await.unwrap();
        assert_eq!(first.len(), 1);
        let lifecycle = Entity::find().one(&ctx.db).await.unwrap().unwrap();
        let now = Utc::now().fixed_offset();
        assert!(matches!(
            Entity::start_at(&ctx.db, lifecycle.id, now).await.unwrap(),
            Admission::Started { attempt: 1 }
        ));
        sqlt::clear(&pool).await.unwrap();
        recover_pending(&ctx).await.unwrap();
        assert!(sqlt::get_jobs(&pool, None, None).await.unwrap().is_empty());

        let expired = Utc.timestamp_opt(1_000, 0).unwrap().fixed_offset();
        let mut lifecycle = lifecycle.into_active_model();
        lifecycle.lease_until = Set(Some(expired));
        let id = lifecycle.update(&ctx.db).await.unwrap().id;
        let (a, b) = tokio::join!(recover_pending(&ctx), recover_pending(&ctx));
        a.unwrap();
        b.unwrap();
        let retried = sqlt::get_jobs(&pool, None, None).await.unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].data, first[0].data);
        assert!(
            Entity::finish(&ctx.db, id, Some(1), LifecycleStatus::Completed, None)
                .await
                .is_err()
        );
        assert!(matches!(
            Entity::start_at(&ctx.db, id, Utc::now().fixed_offset())
                .await
                .unwrap(),
            Admission::Started { attempt: 2 }
        ));
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn relay_retries_a_failed_delivery_that_never_admitted() {
    use loco_rs::bgworker::JobStatus;
    use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;
    use yorishiro::workers::dispatch::recover_pending;

    if !crate::require_sqlite_backend() {
        return;
    }
    with_sqlite_queue(|ctx, pool, workspace_id| async move {
        embedding_sync::enqueue_for_class(&ctx, args_for(WorkerClass::Shared, workspace_id))
            .await
            .unwrap();
        recover_pending(&ctx).await.unwrap();
        let jobs = sqlt::get_jobs(&pool, None, None).await.unwrap();
        assert_eq!(jobs.len(), 1);
        sea_orm::sqlx::query("UPDATE sqlt_loco_queue SET status = 'failed' WHERE id = ?")
            .bind(&jobs[0].id)
            .execute(&pool)
            .await
            .unwrap();

        // Age the published delivery past the check grace and cooldown.
        let expired = Utc.timestamp_opt(1_000, 0).unwrap().fixed_offset();
        let lifecycle = Entity::find().one(&ctx.db).await.unwrap().unwrap();
        let id = lifecycle.id;
        let mut lifecycle = lifecycle.into_active_model();
        lifecycle.updated_at = Set(expired);
        lifecycle.update(&ctx.db).await.unwrap();
        let outbox = outbox::Entity::find_by_id(id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let mut outbox = outbox.into_active_model();
        outbox.published_at = Set(Some(expired));
        outbox.update(&ctx.db).await.unwrap();

        assert_eq!(
            sqlt::get_jobs(&pool, None, None).await.unwrap()[0].status,
            JobStatus::Failed
        );
        recover_pending(&ctx).await.unwrap();
        assert_eq!(
            sqlt::get_jobs(&pool, None, None).await.unwrap()[0].status,
            JobStatus::Queued
        );
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn relay_records_a_failed_retry_so_the_batch_moves_on() {
    use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;
    use yorishiro::models::queue_job_lifecycles::Entity;
    use yorishiro::workers::dispatch::recover_pending;

    if !crate::require_sqlite_backend() {
        return;
    }
    with_sqlite_queue(|ctx, pool, workspace_id| async move {
        embedding_sync::enqueue_for_class(&ctx, args_for(WorkerClass::Shared, workspace_id))
            .await
            .unwrap();
        recover_pending(&ctx).await.unwrap();
        let jobs = sqlt::get_jobs(&pool, None, None).await.unwrap();
        assert_eq!(jobs.len(), 1);
        sea_orm::sqlx::query("UPDATE sqlt_loco_queue SET status = 'failed' WHERE id = ?")
            .bind(&jobs[0].id)
            .execute(&pool)
            .await
            .unwrap();

        // Age the published delivery past the check grace and cooldown.
        let expired = Utc.timestamp_opt(1_000, 0).unwrap().fixed_offset();
        let lifecycle = Entity::find().one(&ctx.db).await.unwrap().unwrap();
        let id = lifecycle.id;
        let mut lifecycle = lifecycle.into_active_model();
        lifecycle.updated_at = Set(expired);
        lifecycle.update(&ctx.db).await.unwrap();
        let outbox = outbox::Entity::find_by_id(id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let mut outbox = outbox.into_active_model();
        outbox.published_at = Set(Some(expired));
        outbox.update(&ctx.db).await.unwrap();

        sea_orm::sqlx::query(
            "CREATE TRIGGER fail_retry BEFORE UPDATE ON sqlt_loco_queue \
             WHEN OLD.status = 'failed' \
             BEGIN SELECT RAISE(FAIL, 'test retry failure'); END",
        )
        .execute(&pool)
        .await
        .expect("install temporary retry failure trigger");
        recover_pending(&ctx).await.unwrap();
        sea_orm::sqlx::query("DROP TRIGGER fail_retry")
            .execute(&pool)
            .await
            .unwrap();

        let older_than = (Utc::now() - chrono::Duration::minutes(10)).fixed_offset();
        let still_orphaned = Entity::orphaned_deliveries(&ctx.db, older_than, 50)
            .await
            .unwrap();
        assert_eq!(
            still_orphaned,
            Vec::new(),
            "a failed retry still records the check, so the row leaves the next batch"
        );
        assert_eq!(
            sqlt::get_jobs(&pool, None, None).await.unwrap()[0].status,
            JobStatus::Failed
        );
    })
    .await;
}

/// Target keys group a tenant's workspaces, while shared and official keys span the deployment; limits are opt-in.
mod concurrency {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use uuid::Uuid;
    use yorishiro::models::queue_job_lifecycles::{
        Admission, Column, Entity, LifecycleStatus, Model,
    };
    use yorishiro::workers::embedding_sync::WorkerClass;
    use yorishiro::workers::reindex::{self, ReindexArgs};

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn workspace_of_new_tenant(
        request: &loco_rs::TestServer,
        ctx: &loco_rs::app::AppContext,
    ) -> (Uuid, Uuid) {
        let fixture = crate::requests::fixtures::TestTenant::create(
            request,
            ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        (fixture.tenant_id, fixture.workspace_id)
    }

    async fn workspace_of(ctx: &loco_rs::app::AppContext, tenant_id: Uuid) -> Uuid {
        crate::requests::fixtures::create_workspace(
            ctx,
            tenant_id,
            &format!("target-test-{}", Uuid::now_v7()),
        )
        .await
        .id
    }

    /// Dispatches one reindex job through the production dispatcher and returns the lifecycle row it recorded.
    async fn dispatch(
        ctx: &loco_rs::app::AppContext,
        workspace_id: Uuid,
        class: WorkerClass,
    ) -> Model {
        reindex::enqueue_for_class(
            ctx,
            ReindexArgs {
                lifecycle_id: None,
                workspace_id,
                worker_class: class,
                startup: false,
                actor: None,
            },
        )
        .await
        .expect("dispatch a reindex job");
        Entity::find()
            .filter(Column::WorkspaceId.eq(workspace_id))
            .one(&ctx.db)
            .await
            .expect("read the lifecycle row")
            .expect("the dispatch recorded a lifecycle row")
    }

    async fn start(ctx: &loco_rs::app::AppContext, row: &Model) -> Admission {
        Entity::start_at(&ctx.db, row.id, chrono::Utc::now().fixed_offset())
            .await
            .expect("admit the job")
    }

    fn started(admission: Admission) -> bool {
        matches!(admission, Admission::Started { .. })
    }

    #[cfg(feature = "enterprise")]
    #[tokio::test]
    async fn concurrent_dispatch_enforces_the_class_limit_and_the_official_plan_limit() {
        let overrides = [
            ("initializers.plan_policy_enabled", "true".into()),
            ("initializers.worker_admission.tenant_private", "2".into()),
            ("initializers.worker_admission.official", "".into()),
        ];
        crate::requests::boot_request_with::<yorishiro::App, _, _>(
            &overrides,
            |request, ctx| async move {
                crate::requests::fixtures::install_licence(&ctx, "pro");
                let (tenant, _) = workspace_of_new_tenant(&request, &ctx).await;
                for (class, limit) in [(WorkerClass::TenantPrivate, 2), (WorkerClass::Official, 4)]
                {
                    let mut jobs = Vec::new();
                    for _ in 0..=limit {
                        let workspace = workspace_of(&ctx, tenant).await;
                        let row = dispatch(&ctx, workspace, class).await;
                        assert_eq!(row.plan.as_deref(), Some("pro"));
                        assert_eq!(row.concurrency_limit, Some(limit));
                        jobs.push(row);
                    }
                    let outcomes =
                        futures::future::join_all(jobs.iter().map(|row| start(&ctx, row))).await;
                    assert_eq!(
                        outcomes.iter().filter(|outcome| started(**outcome)).count(),
                        jobs.len() - 1
                    );
                    assert!(outcomes.contains(&Admission::Saturated { attempt: None }));
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn same_tenant_private_jobs_keep_their_key_without_a_default_cap() {
        let overrides = [
            ("initializers.plan_policy_enabled", "false".into()),
            ("initializers.worker_admission.tenant_private", "1".into()),
        ];
        crate::requests::boot_request_with::<yorishiro::App, _, _>(
            &overrides,
            |request, ctx| async move {
                let (tenant_a, a_first) = workspace_of_new_tenant(&request, &ctx).await;
                let a_second = workspace_of(&ctx, tenant_a).await;
                let b_first = workspace_of(&ctx, tenant_a).await;

                let first = dispatch(&ctx, a_first, WorkerClass::TenantPrivate).await;
                let second = dispatch(&ctx, a_second, WorkerClass::TenantPrivate).await;
                let other = dispatch(&ctx, b_first, WorkerClass::TenantPrivate).await;

                assert_eq!(
                    first.concurrency_key.as_deref(),
                    Some(format!("tenant_private:tenant:{tenant_a}").as_str())
                );
                assert_eq!(second.concurrency_key, first.concurrency_key);
                assert_eq!(
                    other.concurrency_key.as_deref(),
                    Some(format!("tenant_private:tenant:{tenant_a}").as_str())
                );
                assert_eq!(first.concurrency_limit, None);

                assert!(started(start(&ctx, &first).await));
                assert!(started(start(&ctx, &second).await));
                assert!(started(start(&ctx, &other).await));
            },
        )
        .await;
    }

    #[cfg(feature = "enterprise")]
    #[tokio::test]
    async fn cross_tenant_private_jobs_keep_distinct_keys_without_default_caps() {
        if !crate::require_postgres_backend() {
            return;
        }
        let overrides = [
            crate::requests::max_tenants(0),
            ("initializers.plan_policy_enabled", "false".into()),
            ("initializers.worker_admission.tenant_private", "1".into()),
        ];
        crate::requests::boot_request_with::<yorishiro::App, _, _>(
            &overrides,
            |request, ctx| async move {
                crate::requests::require_licence(&ctx);
                let (tenant_a, a_first) = workspace_of_new_tenant(&request, &ctx).await;
                let a_second = workspace_of(&ctx, tenant_a).await;
                let (tenant_b, b_first) = workspace_of_new_tenant(&request, &ctx).await;
                assert_ne!(tenant_a, tenant_b);

                let first = dispatch(&ctx, a_first, WorkerClass::TenantPrivate).await;
                let second = dispatch(&ctx, a_second, WorkerClass::TenantPrivate).await;
                let other = dispatch(&ctx, b_first, WorkerClass::TenantPrivate).await;

                assert_eq!(
                    first.concurrency_key.as_deref(),
                    Some(format!("tenant_private:tenant:{tenant_a}").as_str())
                );
                assert_eq!(second.concurrency_key, first.concurrency_key);
                assert_eq!(
                    other.concurrency_key.as_deref(),
                    Some(format!("tenant_private:tenant:{tenant_b}").as_str())
                );
                assert_ne!(other.concurrency_key, first.concurrency_key);
                assert_eq!(first.concurrency_limit, None);

                assert!(started(start(&ctx, &first).await));
                assert!(started(start(&ctx, &second).await));
                assert!(started(start(&ctx, &other).await));
            },
        )
        .await;
    }

    #[tokio::test]
    async fn same_tenant_shared_and_official_jobs_keep_their_keys_without_default_caps() {
        let overrides = [
            ("initializers.plan_policy_enabled", "false".into()),
            ("initializers.worker_admission.shared", "1".into()),
            ("initializers.worker_admission.official", "1".into()),
        ];
        crate::requests::boot_request_with::<yorishiro::App, _, _>(
            &overrides,
            |request, ctx| async move {
                let (tenant_id, _) = workspace_of_new_tenant(&request, &ctx).await;
                for (class, key) in [
                    (WorkerClass::Shared, "shared:shared"),
                    (WorkerClass::Official, "official:official"),
                ] {
                    let first_workspace = workspace_of(&ctx, tenant_id).await;
                    let second_workspace = workspace_of(&ctx, tenant_id).await;
                    let first = dispatch(&ctx, first_workspace, class).await;
                    let second = dispatch(&ctx, second_workspace, class).await;

                    assert_eq!(first.concurrency_key.as_deref(), Some(key));
                    assert_eq!(second.concurrency_key.as_deref(), Some(key));
                    assert_eq!(
                        first.concurrency_limit, None,
                        "the default {key} cap is disabled"
                    );

                    assert!(started(start(&ctx, &first).await), "{key}");
                    assert!(started(start(&ctx, &second).await), "{key}");
                }
            },
        )
        .await;
    }

    #[cfg(feature = "enterprise")]
    #[tokio::test]
    async fn cross_tenant_shared_and_official_jobs_keep_deployment_keys_without_default_caps() {
        if !crate::require_postgres_backend() {
            return;
        }
        let overrides = [
            crate::requests::max_tenants(0),
            ("initializers.plan_policy_enabled", "false".into()),
            ("initializers.worker_admission.shared", "1".into()),
            ("initializers.worker_admission.official", "1".into()),
        ];
        crate::requests::boot_request_with::<yorishiro::App, _, _>(
            &overrides,
            |request, ctx| async move {
                crate::requests::require_licence(&ctx);
                let (tenant_id, _) = workspace_of_new_tenant(&request, &ctx).await;
                for (class, key) in [
                    (WorkerClass::Shared, "shared:shared"),
                    (WorkerClass::Official, "official:official"),
                ] {
                    let first_workspace = workspace_of(&ctx, tenant_id).await;
                    let (other_tenant, second_workspace) =
                        workspace_of_new_tenant(&request, &ctx).await;
                    assert_ne!(tenant_id, other_tenant);
                    let first = dispatch(&ctx, first_workspace, class).await;
                    let second = dispatch(&ctx, second_workspace, class).await;

                    assert_eq!(first.concurrency_key.as_deref(), Some(key));
                    assert_eq!(second.concurrency_key.as_deref(), Some(key));
                    assert_eq!(
                        first.concurrency_limit, None,
                        "the default {key} cap is disabled"
                    );

                    assert!(started(start(&ctx, &first).await), "{key}");
                    assert!(started(start(&ctx, &second).await), "{key}");
                }
            },
        )
        .await;
    }

    /// A tenant-private job for a workspace that no longer exists has no target, so it is refused and recorded rather than sent to some other worker.
    #[tokio::test]
    async fn a_tenant_private_job_for_an_unknown_workspace_is_refused_and_recorded() {
        crate::requests::boot_request::<yorishiro::App, _, _>(|_request, ctx| async move {
            let missing = Uuid::now_v7();
            let error = reindex::enqueue_for_class(
                &ctx,
                ReindexArgs {
                    lifecycle_id: None,
                    workspace_id: missing,
                    worker_class: WorkerClass::TenantPrivate,
                    startup: false,
                    actor: None,
                },
            )
            .await
            .expect_err("no tenant owns the workspace");
            assert!(error.to_string().contains("worker target lookup failed"));
            let row = Entity::find()
                .filter(Column::WorkspaceId.eq(missing))
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("the refusal is recorded");
            assert_eq!(row.status, LifecycleStatus::Unavailable.as_db_str());
        })
        .await;
    }
}

async fn requeue_stopped_jobs(ctx: &AppContext) {
    let directory = tempfile::tempdir().unwrap();
    let mut command = cli_config(ctx, directory.path());
    let output = tokio::task::spawn_blocking(move || {
        let _directory = directory;
        command
            .args(["jobs", "requeue", "--from-age", "0"])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        output.status.success(),
        "jobs requeue failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[expect(
    clippy::future_not_send,
    reason = "the HTTP test harness uses a thread-local future"
)]
async fn assert_recovered(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    key: &str,
    id: Uuid,
    before: &Value,
    expected_attempt: i32,
) {
    crate::requests::jobs::finish_via_api(request, ctx, id, key, &format!("/api/import-jobs/{id}"))
        .await;
    let recovered = inspect_output(ctx, id).await;
    assert_eq!(recovered["state"], "completed");
    assert_eq!(recovered["dispatch_target"], before["dispatch_target"]);
    assert_eq!(recovered["published_at"], before["published_at"]);
    assert_eq!(recovered["attempt"], expected_attempt);
    if !before["first_admitted_at"].is_null() {
        assert_eq!(recovered["first_admitted_at"], before["first_admitted_at"]);
    }
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn a_saturated_import_waits_for_capacity_on_its_original_target() {
    use crate::requests::jobs::{queue_for_tag, wait_until};
    use loco_rs::app::Hooks;
    use yorishiro::models::queue_job_lifecycles::Admission;
    use yorishiro::workers::target::WorkerTarget;

    if !crate::require_postgres_backend() {
        return;
    }
    let overrides = [
        ("initializers.plan_policy_enabled", "true".into()),
        ("initializers.worker_admission.shared", "1".into()),
        ("queue.num_workers", 2.into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let first = submit_import(&request, &tenant.api_key).await;
        let blocker = ctx.db.begin().await.unwrap();
        yorishiro::db::lock_for_update(&blocker, &format!("import:{first}"))
            .await
            .unwrap();
        let tag = WorkerTarget::Shared.job_tag();
        let mut worker_ctx = ctx.clone();
        let queue = queue_for_tag(&mut worker_ctx, tag.clone()).await;
        let running = queue.clone();
        let worker = tokio::spawn(async move { running.run(vec![tag]).await });
        let outcome = std::panic::AssertUnwindSafe(async {
            let active = wait_until(
                "the first import holds the slot",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(first)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "running")
                },
            )
            .await;
            let waiting = submit_import(&request, &tenant.api_key).await;
            let deferred = wait_until(
                "the second import is deferred",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "retrying")
                },
            )
            .await;
            assert_eq!(deferred.concurrency_limit, Some(1));
            assert_eq!(deferred.concurrency_key, active.concurrency_key);
            assert_eq!(deferred.attempt, 0);
            assert!(deferred.first_admitted_at.is_none());
            let retry_at = deferred.retry_at.expect("saturation schedules a retry");
            assert!(retry_at > deferred.updated_at);
            assert_eq!(
                Entity::start_at(&ctx.db, waiting, deferred.updated_at)
                    .await
                    .unwrap(),
                Admission::NotDue
            );
            let saturated = inspect_output(&ctx, waiting).await;
            assert_eq!(saturated["capacity"], "saturated");
            assert_eq!(saturated["dispatch_target"], WorkerTarget::Shared.job_tag());
            assert!(saturated["queue_start_ms"].is_null());
            blocker.rollback().await.unwrap();
            let completed = wait_until(
                "the deferred import completes",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .filter(|row| row.status == "completed")
                },
            )
            .await;
            assert_eq!(completed.attempt, 1);
            assert_eq!(completed.first_admitted_at, completed.admitted_at);
            assert!(completed.first_admitted_at.unwrap() >= retry_at);
            let diagnostic = inspect_output(&ctx, waiting).await;
            assert_eq!(
                diagnostic["dispatch_target"],
                WorkerTarget::Shared.job_tag()
            );
            assert!(diagnostic["queue_start_ms"].is_u64());
        })
        .catch_unwind()
        .await;
        App::on_shutdown(&worker_ctx).await;
        queue.shutdown().unwrap();
        let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
        queue.close().await.unwrap();
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        drained.unwrap().unwrap().unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_replacement_worker_recovers_stalled_work_on_the_original_target() {
    let overrides = [("queue.num_workers", 1.into())];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        // PostgreSQL can hold the import's advisory lock without blocking lifecycle admission.
        if ctx.db.get_database_backend() != sea_orm::DatabaseBackend::Postgres {
            return;
        }
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let id = submit_import(&request, &tenant.api_key).await;
        let blocker = ctx.db.begin().await.unwrap();
        yorishiro::db::lock_for_update(&blocker, &format!("import:{id}"))
            .await
            .unwrap();

        let directory = tempfile::tempdir().unwrap();
        let mut child = cli_config(&ctx, directory.path())
            .args(["start", "--worker=job-target:shared"])
            .spawn()
            .unwrap();
        let outcome = std::panic::AssertUnwindSafe(async {
            let attempt = crate::requests::jobs::wait_until(
                "the worker takes a lease before blocking on the import",
                Duration::from_secs(20),
                || async {
                    let row = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
                    row.lease_until.map(|_| row.attempt)
                },
            )
            .await;
            let waiting_id = submit_import(&request, &tenant.api_key).await;
            crate::requests::jobs::wait_until(
                "the waiting job is published",
                Duration::from_secs(20),
                || async {
                    Entity::find_by_id(waiting_id)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .and_then(|job| job.provider_job_id)
                },
            )
            .await;
            let active = inspect_output(&ctx, id).await;
            let waiting = inspect_output(&ctx, waiting_id).await;
            assert_eq!(waiting["state"], "queued");
            assert_eq!(waiting["worker_availability"], "unknown");
            assert_eq!(waiting["target_worker_availability"], "lease_active");
            assert_eq!(
                waiting["target_worker_lease_until"],
                active["worker_lease_until"]
            );
            (attempt, active, waiting_id, waiting)
        })
        .catch_unwind()
        .await;
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        let status = child.wait().unwrap();
        blocker.rollback().await.unwrap();
        let (attempt, active, waiting_id, waiting) =
            outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        assert!(
            !status.success(),
            "the worker must stop before it completes"
        );
        assert_eq!(active["worker_availability"], "lease_active");
        assert!(active["worker_lease_until"].is_string());

        assert_stopped_worker_lease_expires(&ctx, id, attempt, &active).await;
        let after_loss = inspect_output(&ctx, waiting_id).await;
        assert_eq!(after_loss["target_worker_availability"], "unknown");
        assert!(after_loss["target_worker_lease_until"].is_null());
        assert_eq!(after_loss["dispatch_target"], waiting["dispatch_target"]);
        assert_eq!(after_loss["published_at"], waiting["published_at"]);
        assert_eq!(after_loss["state"], "queued");
        assert_eq!(after_loss["attempt"], 0);

        let republished = recover_expired_dispatch(&ctx, id, &active).await;

        // Return the old provider delivery as well; it must not admit another attempt.
        requeue_stopped_jobs(&ctx).await;
        for (job_id, before, expected_attempt) in
            [(id, republished, attempt + 1), (waiting_id, waiting, 1)]
        {
            assert_recovered(
                &request,
                &ctx,
                &tenant.api_key,
                job_id,
                &before,
                expected_attempt,
            )
            .await;
        }

        assert_recovered_attempts_in_trail(&ctx, id, attempt).await;
    })
    .await;
}

async fn recover_expired_dispatch(ctx: &AppContext, id: Uuid, active: &Value) -> Value {
    yorishiro::workers::dispatch::recover_pending(ctx)
        .await
        .unwrap();
    let republished = inspect_output(ctx, id).await;
    assert_eq!(republished["state"], "retrying");
    assert_eq!(republished["dispatch_target"], active["dispatch_target"]);
    assert_eq!(
        republished["first_admitted_at"],
        active["first_admitted_at"]
    );
    assert!(republished["published_at"].is_string());
    assert_ne!(republished["published_at"], active["published_at"]);
    republished
}

async fn assert_recovered_attempts_in_trail(ctx: &AppContext, id: Uuid, attempt: i32) {
    use sea_orm::{ColumnTrait, QueryFilter, QueryOrder};
    use yorishiro::models::_entities::api_events;

    let events = api_events::Entity::find()
        .filter(api_events::Column::JobId.eq(id))
        .filter(api_events::Column::Phase.eq("started"))
        .order_by_asc(api_events::Column::Id)
        .all(&ctx.db)
        .await
        .unwrap();
    let attempts: Vec<_> = events.iter().map(|event| event.attempt).collect();
    assert_eq!(attempts, [Some(attempt), Some(attempt + 1)]);
    assert!(events.iter().all(|event| event.outcome.is_none()));
}

async fn assert_stopped_worker_lease_expires(
    ctx: &AppContext,
    id: Uuid,
    attempt: i32,
    active: &Value,
) {
    // Move the stopped worker's lease into the past without waiting for the lease period.
    let now = Utc::now().fixed_offset();
    let expired = now - chrono::TimeDelta::seconds(1);
    assert!(
        Entity::renew_at(
            &ctx.db,
            id,
            attempt,
            expired - yorishiro::models::queue_job_lifecycles::lease_duration(),
        )
        .await
        .unwrap()
    );
    let lost = inspect_output(ctx, id).await;
    assert_eq!(lost["worker_availability"], "lease_expired");
    let deadline =
        chrono::DateTime::parse_from_rfc3339(lost["worker_lease_until"].as_str().unwrap()).unwrap();
    assert!(deadline < now);
    assert_eq!(lost["dispatch_target"], active["dispatch_target"]);
    assert_eq!(lost["published_at"], active["published_at"]);
    assert_eq!(lost["attempt"], attempt);
    assert_eq!(lost["state"], "running");
}

/// The refusal is recorded although the caller's transaction, which enqueued the job, rolls back.
#[tokio::test]
async fn a_refusal_inside_a_callers_transaction_is_still_recorded() {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use yorishiro::models::_entities::queue_job_lifecycles::{Column, Entity};
    use yorishiro::workers::queue::QueuePolicy;

    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        ctx.shared_store
            .remove::<std::sync::Arc<dyn QueuePolicy>>()
            .expect("boot installs the edition's production policy");
        let response = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .text("")
            .await;
        assert!(
            response.status_code().is_server_error(),
            "{}",
            response.text()
        );
        crate::requests::jobs::wait_until(
            "the refusal is recorded",
            Duration::from_secs(20),
            || async {
                Entity::find()
                    .filter(Column::WorkspaceId.eq(tenant.workspace_id))
                    .filter(Column::Status.eq("unavailable"))
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .map(|_| ())
            },
        )
        .await;
    })
    .await;
}
