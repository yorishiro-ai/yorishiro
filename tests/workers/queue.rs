#[cfg(feature = "enterprise")]
use chrono::Utc;
#[cfg(feature = "enterprise")]
use futures::FutureExt;
#[cfg(feature = "enterprise")]
use loco_rs::app::Hooks;
#[cfg(feature = "enterprise")]
use loco_rs::bgworker::BackgroundWorker;
#[cfg(feature = "enterprise")]
use loco_rs::prelude::*;
use std::sync::Arc;
#[cfg(feature = "enterprise")]
use std::time::Duration;
use yorishiro::App;
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::queue::*;
mod upstream_fixes;

#[cfg(feature = "enterprise")]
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
                api_key: "priority-test".into(),
                ..crate::http_stub::openai_config(&server.url, "priority-test", 768)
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

#[tokio::test]
async fn the_installed_policy_decides_and_a_missing_one_refuses() {
    crate::requests::boot_request::<App, _, _>(|request, ctx| async move {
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
            .remove::<Arc<dyn QueuePolicy>>()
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
