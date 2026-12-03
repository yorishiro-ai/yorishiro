use loco_rs::bgworker::BackgroundWorker;
use loco_rs::prelude::*;
use sea_orm::sqlx::{Connection, sqlite::SqliteConnection};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

use yorishiro::edition::ee::workers::infer_fill::*;

#[tokio::test]
async fn rejects_a_missing_queue_before_creating_a_job() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, mut ctx| async move {
        let fixture = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        ctx.queue_provider = None;

        let error = enqueue_infer_fill(&ctx, &actor(&ctx, &fixture.api_key).await, "note".into())
            .await
            .expect_err("missing queue must fail");

        assert!(matches!(
            error,
            yorishiro::YorishiroError::BackendUnavailable { .. }
        ));
    })
    .await;
}

#[tokio::test]
async fn relay_dispatches_infer_fill_using_the_registered_worker_class() {
    use futures::FutureExt;
    use loco_rs::{app::Hooks, bgworker::JobStatus};
    use yorishiro::workers::target::WorkerTarget;

    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let fixture =
            crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default()).await;
        let provider = crate::http_stub::llm_provider().await;
        request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", fixture.api_key))
            .json(&serde_json::json!({"base_url":provider.url, "model":"test-model", "api_key":"sk-test"}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        define_schema(&request, &fixture.api_key, "note").await;
        let db = ctx.db.clone();
        let target = WorkerTarget::Shared;
        let mut ctx = ctx;
        let queue = crate::requests::jobs::job_target_queue(&mut ctx, target).await;
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &fixture.api_key).await, "note".into())
            .await
            .unwrap();
        let job_id = Uuid::parse_str(&job_id).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let relayed = crate::requests::jobs::wait_until(
            "production relay publishes this lifecycle",
            Duration::from_secs(10),
            || async {
                let dump = queue.dump(directory.path(), None, None).await.unwrap();
                let queued: Vec<loco_rs::bgworker::Job> =
                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                queued
                    .into_iter()
                    .find(|job| job.data["job_id"] == job_id.to_string())
            },
        )
        .await;
        assert_eq!(relayed.name, InferFillWorker::class_name());
        assert_eq!(relayed.status, JobStatus::Queued);
        assert_eq!(relayed.tags, Some(vec![target.job_tag()]));
        let provider = queue.clone();
        let runner = tokio::spawn(async move { provider.run(vec![target.job_tag()]).await });
        let result = std::panic::AssertUnwindSafe(crate::requests::jobs::try_wait_until(
            Duration::from_secs(10),
            || async {
                let job = yorishiro::edition::ee::models::inference_jobs::get(&db, job_id)
                    .await
                    .unwrap()
                    .expect("inference job remains until consumed");
                (job.attempt > 0).then_some(())
            },
        ))
        .catch_unwind()
        .await;
        yorishiro::App::on_shutdown(&ctx).await;
        queue.shutdown().unwrap();
        tokio::time::timeout(Duration::from_secs(10), runner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match result {
            Ok(Some(())) => {
                let dump = queue.dump(directory.path(), None, None).await.unwrap();
                let jobs: Vec<loco_rs::bgworker::Job> =
                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                queue.close().await.unwrap();
                let job = jobs
                    .iter()
                    .find(|job| job.data["job_id"] == job_id.to_string())
                    .expect("relay job remains after consumption");
                assert_eq!(job.status, JobStatus::Completed);
            }
            Ok(None) => {
                queue.close().await.unwrap();
                panic!("registered InferFillWorker did not consume the relay job in time");
            }
            Err(panic) => {
                queue.close().await.unwrap();
                std::panic::resume_unwind(panic);
            }
        }
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario holds the queue lock while a second producer commits"
)]
async fn stalled_provider_enqueue_does_not_block_new_dispatch_records() {
    use futures::FutureExt;
    use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;

    if !crate::require_sqlite_backend() {
        return;
    }
    // Lock only the owned queue file, leaving the producer database writable.
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let Some(loco_rs::config::QueueConfig::Sqlite(config)) = ctx.config.queue.as_ref() else {
            return;
        };
        let fixture =
            crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default()).await;
        let provider = crate::http_stub::llm_provider().await;
        request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", fixture.api_key))
            .json(&serde_json::json!({"base_url":provider.url, "model":"test-model", "api_key":"sk-test"}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        define_schema(&request, &fixture.api_key, "note").await;
        define_schema(&request, &fixture.api_key, "next-note").await;
        let mut blocker = SqliteConnection::connect(&config.uri).await.unwrap();
        sea_orm::sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut blocker)
            .await
            .unwrap();

        let stalled_job =
            enqueue_infer_fill(&ctx, &actor(&ctx, &fixture.api_key).await, "note".into())
                .await
                .unwrap();
        let stalled_id = Outbox::find()
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["job_id"] == stalled_job)
            .unwrap()
            .id;
        let relay_ctx = ctx.clone();
        let relay = tokio::spawn(async move {
            yorishiro::workers::dispatch::recover_pending(&relay_ctx).await;
        });
        let mut producer_job = None;
        let result = std::panic::AssertUnwindSafe(async {
            crate::requests::jobs::wait_until(
                "relay claims the dispatch while the real queue is locked",
                Duration::from_secs(2),
                || async {
                    let row = Outbox::find_by_id(stalled_id)
                        .one(&ctx.db)
                        .await
                        .unwrap()
                        .unwrap();
                    if row.claim_token.is_some() {
                        assert!(row.published_at.is_none());
                        return Some(());
                    }
                    None
                },
            )
            .await;

            producer_job = Some(
                tokio::time::timeout(
                    Duration::from_secs(2),
                    enqueue_infer_fill(
                        &ctx,
                        &actor(&ctx, &fixture.api_key).await,
                        "next-note".into(),
                    ),
                )
                .await
                .expect("producer commits while provider enqueue remains stalled")
                .unwrap(),
            );
        })
        .catch_unwind()
        .await;

        sea_orm::sqlx::query("ROLLBACK")
            .execute(&mut blocker)
            .await
            .unwrap();
        blocker.close().await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), relay)
            .await
            .unwrap()
            .unwrap();
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
        let published = Outbox::find_by_id(stalled_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert!(published.published_at.is_some());
        let producer_job = producer_job.unwrap();
        assert!(
            Outbox::find()
                .all(&ctx.db)
                .await
                .unwrap()
                .iter()
                .any(|row| row.payload["job_id"] == producer_job)
        );
    })
    .await;
}

async fn deliver_lifecycle(ctx: &AppContext, lifecycle_id: Uuid) {
    use futures::FutureExt;
    use loco_rs::{app::Hooks, bgworker::JobStatus};
    use yorishiro::workers::target::WorkerTarget;

    let target = WorkerTarget::Shared;
    let mut worker_ctx = ctx.clone();
    let queue = crate::requests::jobs::job_target_queue(&mut worker_ctx, target).await;
    let running = queue.clone();
    let worker = tokio::spawn(async move { running.run(vec![target.job_tag()]).await });
    let directory = tempfile::tempdir().unwrap();
    let outcome = std::panic::AssertUnwindSafe(crate::requests::jobs::try_wait_until(
        Duration::from_secs(10),
        || async {
            let dump = queue.dump(directory.path(), None, None).await.unwrap();
            let jobs: Vec<loco_rs::bgworker::Job> =
                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
            jobs.iter()
                .any(|job| {
                    job.data["lifecycle_id"] == lifecycle_id.to_string()
                        && job.status == JobStatus::Completed
                })
                .then_some(())
        },
    ))
    .catch_unwind()
    .await;
    yorishiro::App::on_shutdown(&worker_ctx).await;
    queue.shutdown().unwrap();
    let drained = tokio::time::timeout(Duration::from_secs(10), worker).await;
    queue.close().await.unwrap();
    match outcome {
        Ok(result) => result.expect("real queue completes the lifecycle delivery"),
        Err(panic) => std::panic::resume_unwind(panic),
    }
    drained.unwrap().unwrap().unwrap();
}

/// Holds responses until released, recording overlapping requests without timing assumptions.
async fn controlled_llm() -> (
    crate::http_stub::HttpStub,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Semaphore>,
) {
    use axum::{Json, Router, routing::post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let (task_entered, task_release) = (entered.clone(), release.clone());
    let (task_flight, task_peak) = (in_flight.clone(), peak.clone());
    let router = Router::new().route("/chat/completions", post(move |Json(body): Json<serde_json::Value>| {
            let (flight, peak) = (task_flight.clone(), task_peak.clone());
            let (entered, release) = (task_entered.clone(), task_release.clone());
        async move {
            if body["messages"][0]["content"].as_str().is_some_and(|text| text.contains("provider check")) {
                return Json(serde_json::json!({"choices":[{"message":{"content":"{}"}}]}));
            }
            let now = flight.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
                entered.notify_one();
                release.acquire().await.expect("release LLM response").forget();
            flight.fetch_sub(1, Ordering::SeqCst);
            Json(serde_json::json!({"choices":[{"message":{"content":"{\"summary\":\"proposed\"}"}}]}))
        }
    }));
    (
        crate::http_stub::HttpStub::start(router).await,
        in_flight,
        peak,
        entered,
        release,
    )
}

async fn gated_llm() -> (
    crate::http_stub::HttpStub,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Semaphore>,
) {
    use axum::{Json, Router, routing::post};

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let task_entered = entered.clone();
    let task_release = release.clone();
    let router = Router::new().route("/chat/completions", post(move |Json(body): Json<serde_json::Value>| {
        let (entered, release) = (task_entered.clone(), task_release.clone());
        async move {
            if body["messages"][0]["content"].as_str().is_some_and(|text| text.contains("provider check")) {
                return Json(serde_json::json!({"choices":[{"message":{"content":"{}"}}]}));
            }
            entered.notify_one();
            release.acquire().await.expect("release gated LLM").forget();
            Json(serde_json::json!({"choices":[{"message":{"content":"{\"summary\":\"old-schema-proposal\"}"}}]}))
        }
    }));
    (
        crate::http_stub::HttpStub::start(router).await,
        entered,
        release,
    )
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "gated LLM replies verify that schema replacement and attempt reclamation cannot publish stale proposals"
)]
async fn schema_change_during_llm_call_rejects_the_old_schema_proposal() {
    use yorishiro::edition::ee::models::{inference_jobs, inference_proposals};

    let (llm, entered, release) = gated_llm().await;
    let base_url = llm.url.clone();
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let setup = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let _entity_id = crate::requests::fixtures::rest_create_entity(&request, &setup).await;
        let first_update = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "name": "note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "summary": { "type": "string" },
                    "extra": { "type": "string" }
                } } }
            }))
            .await;
        assert_eq!(first_update.status_code(), 201, "{}", first_update.text());
        let llm_key = request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "base_url": base_url,
                "model": "test-model",
                "api_key": "sk-test"
            }))
            .await;
        assert_eq!(llm_key.status_code(), 204, "{}", llm_key.text());

        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
            .await
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        let dispatch = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["job_id"] == job_id.to_string())
            .unwrap();
        let lifecycle_id = dispatch.id;
        let args: InferFillArgs = serde_json::from_value(dispatch.payload).unwrap();
        let first_args = args.clone();
        let worker = InferFillWorker::build(&ctx);
        let run = tokio::spawn(async move {
            worker.perform(first_args).await
        });

        if tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.is_err() {
            let lifecycle = yorishiro::models::_entities::queue_job_lifecycles::Entity::find_by_id(lifecycle_id)
                .one(&ctx.db).await.unwrap();
            let dispatch = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(lifecycle_id)
                .one(&ctx.db).await.unwrap();
            let job = inference_jobs::get(&ctx.db, job_id).await;
            let dispatch_state = dispatch.map(|row| (row.published_at, row.last_attempt_at, row.claim_until));
            let lifecycle_state = lifecycle.map(|row| (row.status, row.attempt, row.provider_job_id, row.error));
            panic!("worker did not reach LLM: delivery_finished={}, lifecycle={lifecycle_state:?}, dispatch={dispatch_state:?}, inference={:?}", run.is_finished(), job.map(|row| row.map(|row| row.status)));
        }
        let replacement = request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "name": "note",
                "entity_types": { "note": { "fields": {
                    "title": { "type": "string", "required": true },
                    "summary": { "type": "string" },
                    "extra": { "type": "string" },
                    "later": { "type": "string" }
                } } }
            }))
            .await;
        assert_eq!(replacement.status_code(), 201, "{}", replacement.text());

        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("worker finishes after the LLM reply")
            .unwrap()
            .expect("schema-change retry is durably deferred by the real worker");

        let proposals = inference_proposals::for_job(&ctx.db, setup.workspace_id, job_id)
            .await
            .expect("read proposals");
        assert!(
            proposals.is_empty(),
            "stale schema proposals were written: {proposals:?}"
        );
        let job = inference_jobs::get(&ctx.db, job_id)
            .await
            .expect("read inference job")
            .expect("inference job exists");
        assert_eq!(job.status, inference_jobs::InferenceJobStatus::Queued);
        assert_eq!(job.attempt, 1);

        let worker = InferFillWorker::build(&ctx);
        let release_retry = async {
            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await
                .expect("the retry reaches the provider");
            release.add_permits(1);
        };
        let (retry, ()) = tokio::join!(worker.perform(args), release_retry);
        retry.unwrap();
        let job = inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap();
        assert_eq!(job.status, inference_jobs::InferenceJobStatus::Completed);
        assert_eq!(job.attempt, 2);

        // A reclaimed inference attempt must not accept the first attempt's late LLM answer.
        let entity = request
            .post("/api/entities")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({
                "schema_name": "note",
                "entity_type": "note",
                "data": { "title": "second entity" }
            }))
            .await;
        assert_eq!(entity.status_code(), 201, "{}", entity.text());
        let _entity_id: Uuid = entity.json::<serde_json::Value>()["entity_id"]
            .as_str()
            .expect("entity id")
            .parse()
            .expect("UUID entity id");
        let reclaimed_job_id =
            enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
                .await
                .unwrap()
                .parse::<Uuid>()
                .unwrap();
        let reclaimed_lifecycle_id =
            yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find()
                .all(&ctx.db)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.payload["job_id"] == reclaimed_job_id.to_string())
                .unwrap()
                .id;
        let delivery_ctx = ctx.clone();
        let reclaimed_run = tokio::spawn(async move {
            deliver_lifecycle(&delivery_ctx, reclaimed_lifecycle_id).await;
        });
        tokio::time::timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("reclaimed job reached the external LLM call");
        assert!(
            inference_jobs::fail_attempt(&ctx.db, reclaimed_job_id, 1, "test reclaim")
                .await
                .expect("retire original attempt")
        );
        assert!(
            inference_jobs::reconcile_attempt(&ctx.db, reclaimed_job_id, 2)
                .await
                .expect("admit replacement attempt")
        );
        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(5), reclaimed_run)
            .await
            .expect("stale LLM reply is rejected")
            .expect("stale attempt is fenced by the real worker");
        let stale_proposals =
            inference_proposals::for_job(&ctx.db, setup.workspace_id, reclaimed_job_id)
                .await
                .expect("read reclaim proposals");
        assert!(
            stale_proposals.is_empty(),
            "stale attempt proposals were written: {stale_proposals:?}"
        );
        let replacement = inference_jobs::get(&ctx.db, reclaimed_job_id)
            .await
            .expect("read replacement attempt")
            .expect("replacement inference job exists");
        assert_eq!(
            replacement.status,
            inference_jobs::InferenceJobStatus::Running
        );
        assert_eq!(replacement.attempt, 2);
    })
    .await;
}

#[tokio::test]
async fn inference_completion_counts_saved_proposals_after_redelivery() {
    check_inference_completion(true).await;
}

#[tokio::test]
async fn cancelled_inference_completion_does_not_block_the_next_job() {
    check_inference_completion(false).await;
}

#[expect(
    clippy::future_not_send,
    reason = "the REST test client is thread-local"
)]
async fn check_inference_completion(replay: bool) {
    use axum::http::StatusCode;
    use sea_orm::{ColumnTrait, QueryFilter, sea_query::Expr};
    use yorishiro::edition::ee::models::{inference_jobs, inference_proposals};
    use yorishiro::models::{queue_job_lifecycles as lifecycle, schema_schemas};

    let (llm, entered, release) = gated_llm().await;
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        use crate::requests::fixtures::{TenantArgs, TestTenant, rest_create_entity};
        use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;

        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let entity_id = rest_create_entity(&request, &setup).await;
        request.post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"name": "note", "entity_types": {"note": {"fields": {
                "title": {"type": "string", "required": true},
                "summary": {"type": "string"}
            }}}}))
            .await.assert_status(StatusCode::CREATED);
        request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"base_url": llm.url, "model": "test-model", "api_key": "sk-test"}))
            .await.assert_status(StatusCode::NO_CONTENT);
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
            .await.unwrap().parse::<Uuid>().unwrap();
        let dispatch = Outbox::find().all(&ctx.db).await.unwrap().into_iter()
            .find(|row| row.payload["job_id"] == job_id.to_string()).unwrap();
        let args: InferFillArgs = serde_json::from_value(dispatch.payload).unwrap();
        if replay {
            let admission = lifecycle::Entity::start_at(&ctx.db, dispatch.id, chrono::Utc::now().fixed_offset()).await.unwrap();
            assert!(matches!(admission, lifecycle::Admission::Started { attempt: 1 }));
            assert!(inference_jobs::reconcile_attempt(&ctx.db, job_id, 1).await.unwrap());
            let schema = schema_schemas::get_active_schema(&ctx.db, setup.workspace_id, "note").await.unwrap();
            let inserted = inference_proposals::record_batch_attempt(
                &ctx.db, setup.workspace_id, job_id, 1, schema.id, schema.version,
                [(entity_id, "summary".into(), serde_json::json!("saved before redelivery"))],
            ).await.unwrap();
            assert_eq!(inserted, 1);
            lifecycle::Entity::update_many()
                .col_expr(lifecycle::Column::LeaseUntil, Expr::value(chrono::Utc::now() - chrono::Duration::minutes(5)))
                .filter(lifecycle::Column::Id.eq(dispatch.id))
                .exec(&ctx.db).await.unwrap();
        }
        let worker = InferFillWorker::build(&ctx);
        let unblock = async {
            tokio::time::timeout(Duration::from_secs(5), entered.notified()).await.unwrap();
            if !replay {
                lifecycle::Entity::finish(&ctx.db, dispatch.id, Some(1), lifecycle::LifecycleStatus::Cancelled, None)
                    .await.unwrap();
            }
            release.add_permits(1);
        };
        let (result, ()) = tokio::join!(worker.perform(args), unblock);
        let job = inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap();
        let queue = lifecycle::Entity::find_by_id(dispatch.id).one(&ctx.db).await.unwrap().unwrap();
        if replay {
            result.unwrap();
            assert_eq!(job.attempt, 2);
            assert_eq!(job.status, inference_jobs::InferenceJobStatus::Completed);
            assert_eq!(queue.status, "completed");
            assert_eq!((job.proposed, job.skipped), (1, 0));
            let proposals = inference_proposals::for_job(&ctx.db, setup.workspace_id, job_id).await.unwrap();
            assert_eq!(proposals.len(), 1);
            assert_eq!(proposals[0].proposed, "saved before redelivery");
        } else {
            assert!(result.is_err(), "the delivery must not report success without its queue lease");
            assert_eq!(job.status, inference_jobs::InferenceJobStatus::Failed);
            assert_eq!(queue.status, "cancelled");
            let next_id = enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
                .await.unwrap().parse::<Uuid>().unwrap();
            let next = Outbox::find().all(&ctx.db).await.unwrap().into_iter()
                .find(|row| row.payload["job_id"] == next_id.to_string()).unwrap();
            release.add_permits(1);
            worker.perform(serde_json::from_value(next.payload).unwrap()).await.unwrap();
            let next_job = inference_jobs::get(&ctx.db, next_id).await.unwrap().unwrap();
            assert_eq!(next_job.status, inference_jobs::InferenceJobStatus::Completed);
        }
    }).await;
}

#[tokio::test]
async fn inference_and_lifecycle_fail_together_at_the_attempt_limit() {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use yorishiro::edition::ee::models::inference_jobs::{self, InferenceJobStatus};
    use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;
    use yorishiro::models::queue_job_lifecycles::{Entity as Lifecycle, MAX_ATTEMPTS};

    let server = crate::http_stub::HttpStub::start(Router::new().route(
        "/chat/completions",
        post(|Json(body): Json<serde_json::Value>| async move {
            if body["messages"][0]["content"]
                .as_str()
                .is_some_and(|text| text.contains("provider check"))
            {
                return Json(serde_json::json!({"choices":[{"message":{"content":"{}"}}]}))
                    .into_response();
            }
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }),
    ))
    .await;
    let base_url = server.url.clone();
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        use crate::requests::fixtures::{TenantArgs, TestTenant, rest_create_entity};

        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        rest_create_entity(&request, &setup).await;
        request.post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"name": "note", "entity_types": { "note": { "fields": {
                "title": { "type": "string", "required": true },
                "summary": { "type": "string" }
            } } }}))
            .await.assert_status(StatusCode::CREATED);
        request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"base_url": base_url, "model": "test-model", "api_key": "sk-test"}))
            .await.assert_status(StatusCode::NO_CONTENT);
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
            .await.unwrap().parse::<Uuid>().unwrap();
        let dispatch = Outbox::find().all(&ctx.db).await.unwrap()
            .into_iter().find(|row| row.payload["job_id"] == job_id.to_string()).unwrap();
        let args: InferFillArgs = serde_json::from_value(dispatch.payload).unwrap();
        let worker = InferFillWorker::build(&ctx);
        for attempt in 1..=MAX_ATTEMPTS {
            let result = worker.perform(args.clone()).await;
            let job = inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap();
            let lifecycle = Lifecycle::find_by_id(dispatch.id).one(&ctx.db).await.unwrap().unwrap();
            assert_eq!((job.attempt, lifecycle.attempt), (attempt, attempt));
            if attempt == MAX_ATTEMPTS {
                assert!(result.is_err());
                assert_eq!(job.status, InferenceJobStatus::Failed);
                assert_eq!(lifecycle.status, "failed");
                assert!(lifecycle.lease_until.is_none());
            } else {
                result.unwrap();
                assert_eq!(job.status, InferenceJobStatus::Queued);
                assert_eq!(lifecycle.status, "retrying");
            }
        }
        worker.perform(args).await.unwrap();
        assert_eq!(inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap().attempt, MAX_ATTEMPTS);
    }).await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "keeps the HTTP request, duplicate delivery, and due retry in one scenario"
)]
async fn infer_fill_honors_retry_after_for_dispatch_and_duplicate_delivery() {
    use axum::{
        Json, Router,
        http::{StatusCode, header},
        response::IntoResponse,
        routing::post,
    };
    use serde_json::{Value, json};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use yorishiro::models::_entities::queue_job_dispatch_outbox::Entity as Outbox;
    use yorishiro::models::queue_job_dispatch_outbox;
    use yorishiro::models::queue_job_lifecycles::Entity as Lifecycle;

    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let server = crate::http_stub::HttpStub::start(Router::new().route(
        "/chat/completions",
        post(move |Json(body): Json<Value>| {
            let counted = counted.clone();
            async move {
                if !body["messages"][0]["content"]
                    .as_str()
                    .unwrap()
                    .contains("provider check")
                    && counted.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")])
                        .into_response();
                }
                Json(json!({"choices":[{"message":{"content":"{}"}}]})).into_response()
            }
        }),
    ))
    .await;
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        use crate::requests::fixtures::{TenantArgs, TestTenant, rest_create_entity};
        use sea_orm::{ActiveModelTrait, ActiveValue::Set, IntoActiveModel};

        crate::requests::fixtures::install_licence(&ctx, "pro");
        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", setup.api_key);
        rest_create_entity(&request, &setup).await;
        request
            .post("/api/schemas")
            .add_header("Authorization", &auth)
            .json(&json!({"name":"note","entity_types":{"note":{"fields":{
                "title":{"type":"string","required":true}, "summary":{"type":"string"}
            }}}}))
            .await
            .assert_status(StatusCode::CREATED);
        request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", &auth)
            .json(&json!({"base_url":server.url,"model":"test-model","api_key":"sk-test"}))
            .await
            .assert_status(StatusCode::NO_CONTENT);
        let accepted = request
            .post("/api/schemas/active/note/infer-fill")
            .add_header("Authorization", &auth)
            .await;
        accepted.assert_status_ok();
        let job = accepted.json::<Value>()["inference_job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let dispatch = Outbox::find()
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["job_id"] == job)
            .unwrap();
        let args: InferFillArgs = serde_json::from_value(dispatch.payload).unwrap();
        let worker = InferFillWorker::build(&ctx);
        let candidates = queue_job_dispatch_outbox::due_ids(&ctx.db).await.unwrap();
        assert!(candidates.contains(&dispatch.id));
        let before = chrono::Utc::now();
        worker.perform(args.clone()).await.unwrap();
        assert!(
            queue_job_dispatch_outbox::claim_dispatch(&ctx.db, dispatch.id, Uuid::now_v7(), 60,)
                .await
                .unwrap()
                .is_none(),
            "the relay must reject a candidate selected before rearm"
        );
        for _ in 0..3 {
            yorishiro::workers::dispatch::recover_pending(&ctx).await;
            worker.perform(args.clone()).await.unwrap();
        }
        let row = Lifecycle::find_by_id(dispatch.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.status, "retrying");
        assert_eq!(row.attempt, 1);
        assert!(row.retry_at.unwrap() >= before + chrono::TimeDelta::seconds(60));
        assert!(
            Outbox::find_by_id(dispatch.id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .published_at
                .is_none()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Advance the persisted deadline in the fixture instead of waiting a minute.
        let mut elapsed = row.into_active_model();
        elapsed.retry_at = Set(Some(
            (chrono::Utc::now() - chrono::TimeDelta::seconds(1)).into(),
        ));
        elapsed.update(&ctx.db).await.unwrap();
        assert!(
            queue_job_dispatch_outbox::due_ids(&ctx.db)
                .await
                .unwrap()
                .contains(&dispatch.id)
        );
        worker.perform(args).await.unwrap();
        let completed = Lifecycle::find_by_id(dispatch.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, "completed");
        assert_eq!(completed.attempt, 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    })
    .await;
}

/// A worker that dies during the last attempt leaves its row running; the redelivery that finds the lifecycle exhausted must fail the row, because the one-running-job index would otherwise block the workspace.
#[tokio::test]
async fn exhausted_lifecycle_fails_the_abandoned_running_job() {
    use axum::routing::post;
    use sea_orm::sea_query::Expr;
    use yorishiro::edition::ee::models::inference_jobs::{self, InferenceJobStatus};
    use yorishiro::models::_entities::{
        inference_jobs as job_rows, queue_job_dispatch_outbox::Entity as Outbox,
        queue_job_lifecycles as lifecycle_rows,
    };
    use yorishiro::models::queue_job_lifecycles::MAX_ATTEMPTS;

    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/chat/completions",
        post(|| async {
            axum::Json(serde_json::json!({"choices":[{"message":{"content":"{}"}}]}))
        }),
    ))
    .await;
    let base_url = server.url.clone();
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        use crate::requests::fixtures::{TenantArgs, TestTenant, rest_create_entity};

        let setup = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        rest_create_entity(&request, &setup).await;
        request
            .post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(
                &serde_json::json!({"name": "note", "entity_types": { "note": { "fields": {
                "title": { "type": "string", "required": true },
                "summary": { "type": "string" }
            } } }}),
            )
            .await
            .assert_status(axum::http::StatusCode::CREATED);
        request
            .put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"base_url": base_url, "model": "test-model", "api_key": "sk-test"}))
            .await
            .assert_status(axum::http::StatusCode::NO_CONTENT);
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
            .await
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        let dispatch = Outbox::find()
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["job_id"] == job_id.to_string())
            .unwrap();
        let args: InferFillArgs = serde_json::from_value(dispatch.payload).unwrap();
        job_rows::Entity::update_many()
            .col_expr(job_rows::Column::Status, Expr::value("running"))
            .col_expr(job_rows::Column::Attempt, Expr::value(MAX_ATTEMPTS))
            .filter(job_rows::Column::Id.eq(job_id))
            .exec(&ctx.db)
            .await
            .unwrap();
        lifecycle_rows::Entity::update_many()
            .col_expr(lifecycle_rows::Column::Status, Expr::value("running"))
            .col_expr(lifecycle_rows::Column::Attempt, Expr::value(MAX_ATTEMPTS))
            .col_expr(
                lifecycle_rows::Column::LeaseUntil,
                Expr::value(chrono::Utc::now() - chrono::Duration::minutes(5)),
            )
            .filter(lifecycle_rows::Column::Id.eq(dispatch.id))
            .exec(&ctx.db)
            .await
            .unwrap();

        InferFillWorker::build(&ctx).perform(args).await.unwrap();

        let job = inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap();
        assert_eq!(job.status, InferenceJobStatus::Failed);
    })
    .await;
}

/// Two jobs for one workspace never run together, whichever backend: PostgreSQL holds an advisory lock, and SQLite, whose lock is a no-op, relies on the one-running-job-per-workspace index.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "two real consumers verify workspace serialization and deferred redelivery while releasing the LLM gate and draining workers on every outcome"
)]
async fn two_jobs_for_one_workspace_never_run_together() {
    use futures::FutureExt;
    use loco_rs::{app::Hooks, bgworker::JobStatus};
    use std::sync::atomic::Ordering;
    use yorishiro::edition::ee::models::inference_jobs::{self, InferenceJobStatus};
    use yorishiro::edition::ee::models::inference_proposals;
    use yorishiro::workers::target::WorkerTarget;

    let (llm, in_flight, peak, entered, release) = controlled_llm().await;
    let base_url = llm.url.clone();
    crate::requests::boot_request_with::<yorishiro::App, _, _>(
        &[("queue.num_workers", 2.into())],
        |request, ctx| async move {
            let setup = crate::requests::fixtures::TestTenant::create(
                &request,
                &ctx,
                crate::requests::fixtures::TenantArgs::default(),
            )
            .await;
            crate::requests::fixtures::rest_create_entity(&request, &setup).await;
            let next = request
                .post("/api/schemas")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({
                    "name": "note",
                    "entity_types": { "note": { "fields": {
                        "title": { "type": "string", "required": true },
                        "summary": { "type": "string" },
                        "extra": { "type": "string" }
                    } } }
                }))
                .await;
            assert_eq!(next.status_code(), 201, "{:?}", next.text());
            let key = request
                .put("/api/workspace/llm-provider")
                .add_header("Authorization", format!("Bearer {}", setup.api_key))
                .json(&serde_json::json!({
                    "base_url": base_url,
                    "model": "test-model",
                    "api_key": "sk-test"
                }))
                .await;
            assert_eq!(key.status_code(), 204, "{:?}", key.text());

            let mut jobs = Vec::new();
            for _ in 0..2 {
                jobs.push(
                    enqueue_infer_fill(&ctx, &actor(&ctx, &setup.api_key).await, "note".into())
                        .await
                        .expect("enqueue competing inference job")
                        .parse::<Uuid>()
                        .unwrap(),
                );
            }
            let jobs = [jobs[0], jobs[1]];
            let mut worker_ctx = ctx.clone();
            let queue =
                crate::requests::jobs::job_target_queue(&mut worker_ctx, WorkerTarget::Shared)
                    .await;
            let running = queue.clone();
            let runner =
                tokio::spawn(
                    async move { running.run(vec![WorkerTarget::Shared.job_tag()]).await },
                );
            let directory = tempfile::tempdir().unwrap();
            let result = std::panic::AssertUnwindSafe(tokio::time::timeout(
                Duration::from_secs(10),
                async {
                    entered.notified().await;
                    crate::requests::jobs::wait_until(
                        "a competing delivery to complete",
                        Duration::from_secs(10),
                        || async {
                            let dump = queue.dump(directory.path(), None, None).await.unwrap();
                            let queued: Vec<loco_rs::bgworker::Job> =
                                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                    .unwrap();
                            queued
                                .iter()
                                .any(|job| {
                                    jobs.iter().any(|id| job.data["job_id"] == id.to_string())
                                        && job.status == JobStatus::Completed
                                })
                                .then_some(())
                        },
                    )
                    .await;
                    assert_eq!(
                        in_flight.load(Ordering::SeqCst),
                        1,
                        "the first LLM call is still held"
                    );
                    release.add_permits(2);
                    crate::requests::jobs::wait_until(
                        "every inference job to complete",
                        Duration::from_secs(10),
                        || async {
                            let mut completed = 0;
                            for id in jobs {
                                if inference_jobs::get(&ctx.db, id)
                                    .await
                                    .unwrap()
                                    .unwrap()
                                    .status
                                    == InferenceJobStatus::Completed
                                {
                                    completed += 1;
                                }
                            }
                            (completed == jobs.len()).then_some(())
                        },
                    )
                    .await;
                },
            ))
            .catch_unwind()
            .await;
            release.add_permits(2);
            yorishiro::App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(Duration::from_secs(10), runner).await;
            queue.close().await.unwrap();
            match result {
                Ok(result) => {
                    result.expect("competing delivery defers and is redelivered by the real queue");
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();

            assert_eq!(peak.load(Ordering::SeqCst), 1, "LLM calls overlapped");
            assert_eq!(in_flight.load(Ordering::SeqCst), 0);
            for job_id in jobs {
                let job = inference_jobs::get(&ctx.db, job_id)
                    .await
                    .expect("read job")
                    .expect("job exists");
                assert_eq!(job.status, InferenceJobStatus::Completed, "{job:?}");
                assert_eq!(job.attempt, 1, "waiting for a workspace spends no attempt");
                let proposals = inference_proposals::for_job(&ctx.db, setup.workspace_id, job_id)
                    .await
                    .expect("read proposals");
                assert_eq!(proposals.len(), 1, "one proposal per job: {proposals:?}");
            }
        },
    )
    .await;
}

#[tokio::test]
async fn revoked_infer_fill_actor_fails_without_retrying_or_calling_the_provider() {
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let fixture =
            crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default()).await;
        let provider = crate::http_stub::llm_provider().await;
        request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", fixture.api_key))
            .json(&serde_json::json!({"base_url":provider.url, "model":"test-model", "api_key":"sk-test"}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        let tenant_key = crate::requests::fixtures::issue_tenant_key(&ctx, fixture.tenant_id, fixture.owner_id).await;
        let txn = ctx.db.begin().await.unwrap();
        let member = yorishiro::models::tenancy::register_member(&txn, fixture.tenant_id,
            &crate::requests::fixtures::unique_email("infer-iam"), "hunter2-hunter2", None).await.unwrap();
        txn.commit().await.unwrap();
        for mode in ["revoke", "detach", "deny"] {
        let document = serde_json::json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["inference:CreateInferenceJob"],
            "Resource":[format!("yrn:workspace:{}:{}", fixture.tenant_id, fixture.workspace_id)]}]});
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"name":mode,"document":document})).await;
        policy.assert_status(axum::http::StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", member.id);
        request.put(&attachment).add_header("Authorization", format!("Bearer {tenant_key}"))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        let key = crate::requests::fixtures::create_key(
            &ctx.db, fixture.workspace_id,
            Some(member.id)).await.unwrap();
        define_schema(&request, &tenant_key, "note").await;
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &key.plaintext).await, "note".into())
            .await
            .unwrap()
            .parse::<Uuid>()
            .unwrap();
        let lifecycle = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find()
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["job_id"] == job_id.to_string())
            .unwrap()
            .id;
        match mode {
            "revoke" => yorishiro::models::access_keys::Entity::revoke(&ctx.db, key.id).await.unwrap(),
            "detach" => { request.delete(&attachment).add_header("Authorization", format!("Bearer {tenant_key}"))
                .await.assert_status(axum::http::StatusCode::NO_CONTENT); },
            _ => {
                let mut deny = document;
                deny["Statement"][0]["Effect"] = serde_json::json!("Deny");
                crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {tenant_key}"), &policy_id, &deny).await;
            }
        }
        crate::requests::jobs::finish_job(&ctx, lifecycle, "failed", None).await;
        let job = yorishiro::edition::ee::models::inference_jobs::get(&ctx.db, job_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            job.status,
            yorishiro::edition::ee::models::inference_jobs::InferenceJobStatus::Failed
        );
        let proposals = yorishiro::edition::ee::models::inference_proposals::for_job(
            &ctx.db,
            fixture.workspace_id,
            job_id,
        )
        .await
        .unwrap();
         assert!(proposals.is_empty());
         if mode != "revoke" {
             let error = enqueue_infer_fill(&ctx, &actor(&ctx, &key.plaintext).await, "note".into())
                 .await.expect_err("denied IAM permission must reject enqueue");
             assert!(matches!(error, yorishiro::YorishiroError::AccessDenied { .. }));
         }
         if mode != "detach" {
            request.delete(&attachment).add_header("Authorization", format!("Bearer {tenant_key}"))
                .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        }
        }

    })
    .await;
}

#[tokio::test]
async fn revocation_during_llm_call_rejects_the_late_proposal() {
    permission_change_during_llm_call(PermissionChange::RevokeKey).await;
}

#[tokio::test]
async fn policy_detachment_during_llm_call_rejects_the_late_proposal() {
    permission_change_during_llm_call(PermissionChange::DetachPolicy).await;
}

#[tokio::test]
async fn explicit_deny_during_llm_call_rejects_the_late_proposal() {
    permission_change_during_llm_call(PermissionChange::DenyPolicy).await;
}

#[derive(Clone, Copy)]
enum PermissionChange {
    RevokeKey,
    DetachPolicy,
    DenyPolicy,
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn permission_change_during_llm_call(change: PermissionChange) {
    use yorishiro::edition::ee::models::{inference_jobs, inference_proposals};

    let (llm, entered, release) = gated_llm().await;
    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let setup = crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default()).await;
        let entity_id = crate::requests::fixtures::rest_create_entity(&request, &setup).await;
        let response = request.post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"name":"note", "entity_types":{"note":{"fields":{
                "title":{"type":"string","required":true}, "summary":{"type":"string"}, "extra":{"type":"string"}
            }}}})).await;
        assert_eq!(response.status_code(), 201, "{}", response.text());
        let response = request.put("/api/workspace/llm-provider")
            .add_header("Authorization", format!("Bearer {}", setup.api_key))
            .json(&serde_json::json!({"base_url":llm.url,"model":"test-model","api_key":"sk-test"})).await;
        assert_eq!(response.status_code(), 204, "{}", response.text());
        let tenant_key = crate::requests::fixtures::issue_tenant_key(&ctx, setup.tenant_id, setup.owner_id).await;
        let txn = ctx.db.begin().await.unwrap();
        let user = yorishiro::models::tenancy::register_member(
            &txn, setup.tenant_id, &crate::requests::fixtures::unique_email("inflight-member"),
            "hunter2-hunter2", None).await.unwrap();
        txn.commit().await.unwrap();
        let document = serde_json::json!({"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":["inference:CreateInferenceJob"],
            "Resource":[format!("yrn:workspace:{}:{}", setup.tenant_id, setup.workspace_id)]}]});
        let policy = request.post("/api/policies")
            .add_header("Authorization", format!("Bearer {tenant_key}"))
            .json(&serde_json::json!({"name":"inflight-inference","document":document})).await;
        policy.assert_status(axum::http::StatusCode::CREATED);
        let policy_id = policy.json::<serde_json::Value>()["policy_id"].as_str().unwrap().to_owned();
        let attachment = format!("/api/users/{}/policies/{policy_id}", user.id);
        request.put(&attachment).add_header("Authorization", format!("Bearer {tenant_key}"))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        let key = crate::requests::fixtures::create_key(
            &ctx.db, setup.workspace_id, Some(user.id),
        ).await.unwrap();
        let job_id = enqueue_infer_fill(&ctx, &actor(&ctx, &key.plaintext).await, "note".into())
            .await.unwrap().parse::<Uuid>().unwrap();
        let lifecycle = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find()
            .all(&ctx.db).await.unwrap().into_iter()
            .find(|row| row.payload["job_id"] == job_id.to_string()).unwrap().id;
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(5), entered.notified())
                .await.expect("worker reached the LLM");
            let changed = tokio::time::timeout(Duration::from_secs(5), async {
                match change {
                    PermissionChange::RevokeKey => {
                        yorishiro::models::access_keys::Entity::revoke(&ctx.db, key.id).await.unwrap();
                    }
                    PermissionChange::DetachPolicy => {
                        request.delete(&attachment).add_header("Authorization", format!("Bearer {tenant_key}"))
                            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
                    }
                    PermissionChange::DenyPolicy => {
                        let mut deny = document;
                        deny["Statement"][0]["Effect"] = serde_json::json!("Deny");
                        crate::requests::fixtures::replace_policy_document(&request, &format!("Bearer {tenant_key}"), &policy_id, &deny).await;
                    }
                }
            }).await;
            release.add_permits(1);
            changed.expect("permission changes must not wait for the LLM reply");
        };
        tokio::join!(
            crate::requests::jobs::finish_job(&ctx, lifecycle, "failed", None),
            revoke,
        );
        let job = inference_jobs::get(&ctx.db, job_id).await.unwrap().unwrap();
        assert_eq!(job.status, inference_jobs::InferenceJobStatus::Failed);
        assert!(inference_proposals::for_job(&ctx.db, setup.workspace_id, job_id).await.unwrap().is_empty());
        let entity = yorishiro::models::entity_entities::get(&ctx.db, setup.workspace_id, entity_id).await.unwrap();
        assert_eq!(entity.data, serde_json::json!({"title":"original"}));
    }).await;
}

/// Defines the schema `name` in the key's workspace, which `enqueue_infer_fill` requires.
#[expect(
    clippy::future_not_send,
    reason = "the request harness uses thread-local HTTP futures"
)]
async fn define_schema(request: &loco_rs::TestServer, key: &str, name: &str) {
    request
        .post("/api/schemas")
        .add_header("Authorization", format!("Bearer {key}"))
        .json(&serde_json::json!({
            "name": name,
            "entity_types": {"note": {"fields": {"title": {"type": "string", "required": true}}}}
        }))
        .await
        .assert_status(axum::http::StatusCode::CREATED);
}

async fn actor(ctx: &AppContext, key: &str) -> yorishiro::models::access_keys::AuthContext {
    use yorishiro::models::access_keys::Entity;
    if let Some(db) = ctx.shared_store.get::<yorishiro::db::DbHandle>() {
        Entity::authenticate(
            &db,
            &yorishiro::models::access_keys::PresentedCredential::Bearer(key),
            None,
        )
        .await
        .unwrap()
    } else {
        Entity::authenticate_sqlite(
            &ctx.db,
            &yorishiro::models::access_keys::PresentedCredential::Bearer(key),
            None,
        )
        .await
        .unwrap()
    }
}
