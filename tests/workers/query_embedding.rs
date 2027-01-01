use std::sync::Arc;

use futures::FutureExt;
use loco_rs::app::{AppContext, Hooks};
use loco_rs::bgworker::BackgroundWorker;
use loco_rs::bgworker::JobStatus;
use sea_orm::EntityTrait;
use std::time::Duration;
use uuid::Uuid;
use yorishiro::App;
use yorishiro::models::query_embedding_requests::{Entity as Requests, QueryOutcome};
use yorishiro::services::embedding::EmbeddingProvider;
use yorishiro::workers::query_embedding::{QueryEmbeddingArgs, QueryEmbeddingWorker};
use yorishiro::workers::target::WorkerTarget;

use crate::requests::boot_request;

#[tokio::test]
async fn pending_queries_compare_deadlines_as_instants() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let workspace_id = workspace(&request, &ctx).await;
        let now = chrono::Utc::now();
        for (hours, minutes, pending) in [(9, -5, false), (-5, 5, true)] {
            let offset = chrono::FixedOffset::east_opt(hours * 3600).unwrap();
            let deadline = (now + chrono::Duration::minutes(minutes)).with_timezone(&offset);
            let id = Requests::open(&ctx.db, workspace_id, "test", 600, deadline)
                .await
                .unwrap();
            // Preserve the original offset as a pre-fix row would on SQLite.
            let mut row = yorishiro::models::query_embedding_requests::ActiveModel {
                id: sea_orm::ActiveValue::Unchanged(id),
                ..Default::default()
            };
            row.deadline_at = sea_orm::ActiveValue::Set(deadline);
            sea_orm::ActiveModelTrait::update(row, &ctx.db)
                .await
                .unwrap();
            assert_eq!(
                Requests::find_pending(&ctx.db, workspace_id, id)
                    .await
                    .unwrap()
                    .is_some(),
                pending,
                "deadline offset: {offset}"
            );
        }
    })
    .await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn workspace(request: &loco_rs::TestServer, ctx: &AppContext) -> Uuid {
    crate::requests::fixtures::TestTenant::create(
        request,
        ctx,
        crate::requests::fixtures::TenantArgs::default(),
    )
    .await
    .workspace_id
}

async fn provider() -> (
    Arc<dyn EmbeddingProvider>,
    crate::http_stub::HttpStub,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let calls = observed.clone();
            async move {
                assert_eq!(body["model"], "query-http-test");
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                crate::http_stub::embeddings(&body, |text| {
                    let mut vector = vec![0.0_f32; 768];
                    vector[usize::from(text.as_str().unwrap().contains("beta"))] = 1.0;
                    vector
                })
            }
        }),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "query-http-test",
        768,
    ));
    (provider, server, calls)
}

async fn deliver_stale_request(ctx: &AppContext, workspace_id: Uuid, request_id: Uuid) {
    let mut worker_ctx = ctx.clone();
    let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
    // Inject a late provider delivery after its caller's request is gone or expired.
    let provider_id = queue
        .enqueue(
            QueryEmbeddingWorker::class_name(),
            Some(WorkerTarget::Shared.queue()),
            serde_json::to_value(QueryEmbeddingArgs {
                request_id,
                workspace_id,
                correlation_id: None,
                invoked_by: None,
            })
            .unwrap(),
            Some(vec![WorkerTarget::Shared.tag()]),
            None,
        )
        .await
        .unwrap()
        .expect("provider returns the injected delivery ID");
    let running = queue.clone();
    let worker = tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
    let directory = tempfile::tempdir().unwrap();
    let outcome = std::panic::AssertUnwindSafe(crate::requests::jobs::try_wait_until(
        Duration::from_secs(10),
        || async {
            let dump = queue.dump(directory.path(), None, None).await.unwrap();
            let jobs: Vec<loco_rs::bgworker::Job> =
                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
            jobs.iter()
                .any(|job| job.id == provider_id && job.status == JobStatus::Completed)
                .then_some(())
        },
    ))
    .catch_unwind()
    .await;
    App::on_shutdown(&worker_ctx).await;
    queue.shutdown().unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
    queue.close().await.unwrap();
    match outcome {
        Ok(result) => result.expect("real queue finishes the query delivery"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
    drained.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn tenant_disabled_while_query_waits_for_capacity_makes_no_provider_call() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let (provider, _server, calls) = provider().await;
        ctx.shared_store.insert(provider);
        let capacity = Arc::new(tokio::sync::Semaphore::new(0));
        ctx.shared_store.insert(capacity.clone());
        let request_id = Requests::open(
            &ctx.db,
            tenant.workspace_id,
            "alpha",
            60,
            chrono::Utc::now().fixed_offset() + chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        let worker = QueryEmbeddingWorker::build(&ctx);
        let future = worker.perform(QueryEmbeddingArgs {
            request_id,
            workspace_id: tenant.workspace_id,
            correlation_id: None,
            invoked_by: None,
        });
        tokio::pin!(future);
        let waiting_for_capacity = std::future::poll_fn(|cx| {
            assert!(future.as_mut().poll(cx).is_pending());
            // A queued waiter receives the permit before try_acquire can take it.
            capacity.add_permits(1);
            if let Ok(unclaimed) = capacity.try_acquire() {
                unclaimed.forget();
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready(())
        });
        tokio::time::timeout(Duration::from_secs(10), waiting_for_capacity)
            .await
            .expect("worker queues for embedding capacity");
        crate::requests::fixtures::disable_tenant(&ctx, tenant.tenant_id).await;
        assert!(future.await.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(matches!(
            Requests::take(&ctx.db, tenant.workspace_id, request_id)
                .await
                .unwrap(),
            Some(QueryOutcome::Failed(_))
        ));
    })
    .await;
}

#[tokio::test]
async fn a_job_for_a_request_that_is_gone_or_finished_does_nothing() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let ws = workspace(&request, &ctx).await;
        let (provider, _server, calls) = provider().await;
        ctx.shared_store
            .insert(provider.clone() as Arc<dyn EmbeddingProvider>);

        deliver_stale_request(&ctx, ws, Uuid::now_v7()).await;

        let expired = Requests::open(
            &ctx.db,
            ws,
            "alpha",
            60,
            chrono::Utc::now().fixed_offset() + chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
        assert!(Requests::expire(&ctx.db, ws, expired).await.unwrap());
        deliver_stale_request(&ctx, ws, expired).await;
        assert!(
            calls.load(std::sync::atomic::Ordering::SeqCst) == 0,
            "no embedding work was done for either"
        );
        assert_eq!(
            Requests::take(&ctx.db, ws, expired).await.unwrap(),
            Some(QueryOutcome::Expired)
        );
    })
    .await;
}

#[tokio::test]
async fn the_worker_stores_a_vector_of_the_width_the_workspace_holds() {
    let (provider, _server, _) = provider().await;
    harness::boot_with_query_worker(provider, |request, ctx| async move {
        let ws = workspace(&request, &ctx).await;
        let tenant = yorishiro::models::_entities::workspace_workspaces::Entity::find_by_id(ws)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .tenant_id;
        let vector = yorishiro::workers::query_embedding::embed_query(&ctx, tenant, ws, "beta")
            .await
            .unwrap();
        assert_eq!(vector.vector.len(), 768);
        assert_eq!(vector.vector[1], 1.0, "beta is the second axis");
    })
    .await;
}

#[tokio::test]
async fn enqueue_failure_discards_the_request() {
    boot_request::<App, _, _>(|request, mut ctx| async move {
        use crate::requests::fixtures::{TenantArgs, TestTenant};
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        ctx.queue_provider = Some(Arc::new(loco_rs::bgworker::Queue::empty()));
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            yorishiro::workers::query_embedding::embed_query(
                &ctx,
                tenant.tenant_id,
                tenant.workspace_id,
                "discard after queue failure",
            ),
        )
        .await
        .expect("submission fails without waiting for a worker")
        .unwrap_err();
        assert!(matches!(
            error,
            yorishiro::YorishiroError::BackendUnavailable { .. }
        ));
        assert!(Requests::find().one(&ctx.db).await.unwrap().is_none());
    })
    .await;
}

#[tokio::test]
async fn timed_out_submission_cannot_be_answered_by_a_late_delivery() {
    use loco_rs::config::QueueConfig;
    use sea_orm::sqlx::{Connection, sqlite::SqliteConnection};

    crate::requests::boot_request_with::<App, _, _>(
        &[("settings.dispatch.enqueue_timeout_ms", 500.into())],
        |request, ctx| async move {
            let Some(QueueConfig::Sqlite(queue_config)) = ctx.config.queue.as_ref() else {
                return;
            };
            let tenant = crate::requests::fixtures::TestTenant::create(
                &request, &ctx, crate::requests::fixtures::TenantArgs::default(),
            ).await;
            let mut blocker = SqliteConnection::connect(&queue_config.uri).await.unwrap();
            sea_orm::sqlx::query("BEGIN IMMEDIATE").execute(&mut blocker).await.unwrap();
            let submission = yorishiro::workers::query_embedding::embed_query(
                &ctx, tenant.tenant_id, tenant.workspace_id, "discard after queue timeout",
            );
            let find_request = crate::requests::jobs::wait_until(
                "the request commits before submitting to the blocked queue",
                Duration::from_millis(450),
                || async { Requests::find().one(&ctx.db).await.unwrap().map(|row| row.id) },
            );
            let (result, request_id) = tokio::time::timeout(
                Duration::from_secs(2), async { tokio::join!(submission, find_request) },
            ).await.unwrap();
            sea_orm::sqlx::query("ROLLBACK").execute(&mut blocker).await.unwrap();
            blocker.close().await.unwrap();
            assert!(matches!(
                result.unwrap_err(),
                yorishiro::YorishiroError::BackendUnavailable { message } if message.contains("delivery is uncertain")
            ));
            deliver_stale_request(&ctx, tenant.workspace_id, request_id).await;
            assert!(Requests::find_by_id(request_id).one(&ctx.db).await.unwrap().is_none());
            let health = request
                .get("/api/search/health")
                .add_header("Authorization", format!("Bearer {}", tenant.api_key))
                .await;
            health.assert_status_ok();
            let health = health.json::<serde_json::Value>();
            assert_eq!(health["queries_not_accepted"], 1, "{health}");
            assert_eq!(health["state"], "failing", "{health}");
        },
    ).await;
}

#[tokio::test]
async fn the_worker_ignores_elapsed_retention_and_the_scheduled_task_purges_it() {
    use loco_rs::task::Vars;

    boot_request::<App, _, _>(|request, ctx| async move {
        let workspace_id = workspace(&request, &ctx).await;
        let (provider, _server, calls) = provider().await;
        ctx.shared_store
            .insert(provider as Arc<dyn EmbeddingProvider>);
        // Keep the delivery deadline in the future so this tests retention independently.
        let deadline = chrono::Utc::now().fixed_offset() + chrono::Duration::minutes(1);
        let expired = Requests::open(&ctx.db, workspace_id, "expired", 0, deadline)
            .await
            .unwrap();
        let pending = Requests::open(&ctx.db, workspace_id, "pending", 300, deadline)
            .await
            .unwrap();
        deliver_stale_request(&ctx, workspace_id, expired).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        let row = Requests::find_by_id(expired)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "pending");
        assert!(row.result_vector.is_none());

        loco_rs::boot::run_task::<App>(
            &ctx,
            Some(&"purge_query_embeddings".into()),
            &Vars::default(),
        )
        .await
        .unwrap();
        assert!(
            Requests::find_by_id(expired)
                .one(&ctx.db)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            Requests::find_pending(&ctx.db, workspace_id, pending)
                .await
                .unwrap()
                .is_some()
        );
    })
    .await;
}

#[tokio::test]
async fn a_failure_is_recorded_on_the_request_and_returned_to_loco() {
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(|| async {
            (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                [("Retry-After", "3")],
                "model is warming up",
            )
        }),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "test-model",
        768,
    )) as Arc<dyn EmbeddingProvider>;
    harness::boot_with_query_worker(provider, |request, ctx| async move {
        let ws = workspace(&request, &ctx).await;
        let tenant = yorishiro::models::_entities::workspace_workspaces::Entity::find_by_id(ws)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .tenant_id;
        let error = yorishiro::workers::query_embedding::embed_query(&ctx, tenant, ws, "alpha")
            .await
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("HTTP 503"), "{message}");
        assert!(
            !message.contains("model is warming up"),
            "provider response bodies must stay private"
        );
        let directory = tempfile::tempdir().unwrap();
        crate::requests::jobs::wait_until(
            "Loco records the query delivery failure",
            Duration::from_secs(10),
            || async {
                let dump = ctx
                    .queue_provider
                    .as_ref()
                    .unwrap()
                    .dump(directory.path(), None, None)
                    .await
                    .unwrap();
                let jobs: Vec<loco_rs::bgworker::Job> =
                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                let job = jobs.iter().find(|job| {
                    job.data["workspace_id"] == ws.to_string()
                        && job.name == QueryEmbeddingWorker::class_name()
                        && job.status == JobStatus::Failed
                })?;
                let diagnostic = job.data.to_string();
                assert!(diagnostic.contains("HTTP 503"));
                assert!(!diagnostic.contains("model is warming up"));
                Some(())
            },
        )
        .await;
    })
    .await;
}
pub(crate) mod harness;

/// A vector with no direction ranks nothing, so it is a failed embedding rather than a result.
#[tokio::test]
async fn a_zero_query_vector_is_recorded_as_a_failure() {
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(
            |axum::Json(body): axum::Json<serde_json::Value>| async move {
                crate::http_stub::embeddings(&body, |_| vec![0.0_f32; 768])
            },
        ),
    ))
    .await;
    let provider = Arc::new(crate::http_stub::openai_provider(
        &server.url,
        "zero-model",
        768,
    )) as Arc<dyn EmbeddingProvider>;
    harness::boot_with_query_worker(provider, |request, ctx| async move {
        let ws = workspace(&request, &ctx).await;
        let tenant = yorishiro::models::_entities::workspace_workspaces::Entity::find_by_id(ws)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .tenant_id;
        let error = yorishiro::workers::query_embedding::embed_query(&ctx, tenant, ws, "alpha")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("all zeros"), "{error}");
    })
    .await;
}
