//! Covers queue enqueue, priority ordering, worker tags, and provider boundaries.
//! The isolated SQLite-provider cases use separate temporary application and queue files, preserving the permitted SQLite/SQLite pair.

use futures::FutureExt;
use std::sync::Arc;
use std::time::Duration;

use chrono::{TimeZone, Utc};
use loco_rs::app::Hooks;
use loco_rs::bgworker::{BackgroundWorker, sqlt};
use loco_rs::boot::{self, BootResult};
use loco_rs::config::QueueConfig;
use loco_rs::environment::Environment;
use loco_rs::prelude::*;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::_entities::queue_job_lifecycles;
use yorishiro::workers::embedding_sync::{self, EmbeddingSyncArgs, WorkerClass};

use crate::requests::close_app_pools_sqlite;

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
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &boot_res.app_context,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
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
        close_app_pools_sqlite(
            &b.app_context,
            dir.path().join("app.sqlite3").to_str().unwrap(),
        )
        .await;
    }
    if let Some(pool) = queue_pool {
        pool.close().await;
    }
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

fn args_for(class: WorkerClass, workspace_id: Uuid) -> EmbeddingSyncArgs {
    EmbeddingSyncArgs {
        lifecycle_id: None,
        workspace_id,
        entity_id: Uuid::now_v7(),
        worker_class: class,
    }
}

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
        let lifecycle = queue_job_lifecycles::Entity::find()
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
        let lifecycle = queue_job_lifecycles::Entity::find()
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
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
            loco_rs::bgworker::JobStatus::Failed
        );
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one queue consumer verifies competing delivery priorities and drains owned workers even when an assertion fails"
)]
async fn configured_queue_orders_competing_jobs_by_priority() {
    use loco_rs::bgworker::JobStatus;
    use yorishiro::models::query_embedding_requests::Entity as Requests;
    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };
    use yorishiro::workers::query_embedding::{QueryEmbeddingArgs, QueryEmbeddingWorker};
    use yorishiro::workers::target::WorkerTarget;

    let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let arrived = arrived.clone();
            async move {
                arrived
                    .send(body["input"][0].as_str().unwrap().to_owned())
                    .unwrap();
                axum::Json(
                    serde_json::json!({"data": [{"index": 0, "embedding": vec![1.0_f32; 768]}]}),
                )
            }
        }),
    ))
    .await;
    crate::requests::boot_request_with::<App, _, _>(
        &[("queue.num_workers", 1.into())],
        |request, ctx| async move {
            let tenant = crate::requests::fixtures::TestTenant::create(
                &request,
                &ctx,
                crate::requests::fixtures::TenantArgs::default(),
            )
            .await;
            let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url: server.url.clone(),
                api_key: "priority-test".into(),
                model: "priority-test".into(),
                dimensions: 768,
                send_dimensions_param: false,
                query_instruction: String::new(),
                document_prefix: String::new(),
            })) as Arc<dyn EmbeddingProvider>;
            ctx.shared_store.insert(provider);
            let mut worker_ctx = ctx.clone();
            // Ordering is observable with one consumer, as with a single-worker deployment.
            let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
            let mut ids = Vec::new();
            // Fault-inject competing provider deliveries with explicit priorities; request creation and execution use production models and workers.
            for (text, priority) in [("low", 100), ("high", 300)] {
                let request_id = Requests::open(
                    &ctx.db,
                    tenant.workspace_id,
                    text,
                    60,
                    Utc::now().fixed_offset() + chrono::Duration::minutes(1),
                )
                .await
                .unwrap();
                ids.push(
                    queue
                        .enqueue(
                            QueryEmbeddingWorker::class_name(),
                            Some(WorkerTarget::Shared.queue()),
                            QueryEmbeddingArgs {
                                request_id,
                                workspace_id: tenant.workspace_id,
                                correlation_id: None,
                                invoked_by: None,
                            },
                            Some(vec![WorkerTarget::Shared.tag()]),
                            Some(priority),
                        )
                        .await
                        .unwrap()
                        .unwrap(),
                );
            }
            let running = queue.clone();
            let worker =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            let outcome =
                std::panic::AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(5), async {
                    assert_eq!(arrivals.recv().await.as_deref(), Some("high"));
                    assert_eq!(arrivals.recv().await.as_deref(), Some("low"));
                    let directory = tempfile::tempdir().unwrap();
                    crate::requests::jobs::wait_until(
                        "priority deliveries to complete",
                        Duration::from_secs(5),
                        || async {
                            let dump = queue.dump(directory.path(), None, None).await.unwrap();
                            let jobs: Vec<loco_rs::bgworker::Job> =
                                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                    .unwrap();
                            ids.iter()
                                .all(|id| {
                                    jobs.iter().any(|job| {
                                        job.id == *id && job.status == JobStatus::Completed
                                    })
                                })
                                .then_some(())
                        },
                    )
                    .await;
                }))
                .catch_unwind()
                .await;
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            match outcome {
                Ok(result) => result.expect("priority deliveries complete"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
        },
    )
    .await;
}
