use std::{future::Future, sync::Arc, time::Duration};

use futures::FutureExt;
use loco_rs::app::{AppContext, Hooks};
use sea_orm::{ConnectionTrait, EntityTrait};
use uuid::Uuid;
use yorishiro::{App, workers::target::WorkerTarget};

const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Polls `poll` every 20 ms and returns its first `Some`, or `None` once `timeout` has passed.
pub(crate) async fn try_wait_until<T, F, Fut>(timeout: Duration, mut poll: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    tokio::time::timeout(timeout, async {
        loop {
            if let Some(value) = poll().await {
                return value;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .ok()
}

/// [`try_wait_until`] that fails the test with `what` on timeout.
pub(crate) async fn wait_until<T, F, Fut>(what: &str, timeout: Duration, poll: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    try_wait_until(timeout, poll)
        .await
        .unwrap_or_else(|| panic!("timed out waiting for {what}"))
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn finish_via_api(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    id: Uuid,
    key: &str,
    status_path: &str,
) {
    finish_job(ctx, id, "completed", Some((request, key, status_path))).await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn fail_via_api(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    id: Uuid,
    key: &str,
    status_path: &str,
) {
    finish_job(ctx, id, "failed", Some((request, key, status_path))).await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn finish_job(
    ctx: &AppContext,
    id: Uuid,
    expected: &str,
    status_api: Option<(&loco_rs::TestServer, &str, &str)>,
) {
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_test_writer()
                .with_ansi(false),
        )
        .with(
            tracing_subscriber::filter::Targets::new()
                .with_target("yorishiro::workers::dispatch", tracing::Level::WARN)
                .with_target("yorishiro::initializers::queue", tracing::Level::ERROR),
        )
        .try_init();
    let outbox = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(id)
        .one(&ctx.db)
        .await
        .unwrap()
        .unwrap();
    let tag = outbox.tags.unwrap()[0].as_str().unwrap().to_owned();
    let mut worker_ctx = ctx.clone();
    let queue = queue_for_tag(&mut worker_ctx, tag.clone()).await;
    let running = queue.clone();
    let worker = tokio::spawn(async move { running.run(vec![tag]).await });
    let result = std::panic::AssertUnwindSafe(try_wait_until(Duration::from_secs(20), || async {
        let status = if let Some((request, key, path)) = status_api {
            let response = request
                .get(path)
                .add_header("Authorization", format!("Bearer {key}"))
                .await;
            response.assert_status(axum::http::StatusCode::OK);
            response.json::<serde_json::Value>()["status"]
                .as_str()
                .expect("job status")
                .to_owned()
        } else {
            yorishiro::models::queue_job_lifecycles::Entity::find_by_id(id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
                .status
        };
        if !matches!(status.as_str(), "completed" | "failed") {
            return None;
        }
        assert_eq!(status, expected, "worker outcome");
        let directory = tempfile::tempdir().expect("queue result directory");
        let path = queue.dump(directory.path(), None, None).await.unwrap();
        let jobs: Vec<loco_rs::bgworker::Job> =
            serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let expected_status = if expected == "failed" {
            loco_rs::bgworker::JobStatus::Failed
        } else {
            loco_rs::bgworker::JobStatus::Completed
        };
        jobs.iter()
            .any(|job| job.data["lifecycle_id"] == id.to_string() && job.status == expected_status)
            .then_some(())
    }))
    .catch_unwind()
    .await;
    if matches!(&result, Ok(None)) {
        log_worker_timeout(ctx, id, &queue).await;
    }
    App::on_shutdown(&worker_ctx).await;
    let shutdown = queue.shutdown();
    let joined = tokio::time::timeout(Duration::from_secs(10), worker).await;
    let closed = queue.close().await;
    match result {
        Ok(outcome) => {
            outcome.expect("the job must complete on the configured queue provider");
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
    shutdown.expect("shutdown worker queue");
    joined
        .expect("drain worker")
        .expect("join worker")
        .expect("run worker");
    closed.expect("close drained worker queue");
}

async fn log_worker_timeout(ctx: &AppContext, id: Uuid, queue: &loco_rs::bgworker::Queue) {
    let lifecycle = yorishiro::models::queue_job_lifecycles::Entity::find_by_id(id)
        .one(&ctx.db)
        .await;
    let dispatch = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(id)
        .one(&ctx.db)
        .await;
    eprintln!(
        "worker timeout: lifecycle={:?}, dispatch={:?}",
        lifecycle.map(|row| row.map(|row| (row.status, row.attempt, row.provider_job_id))),
        dispatch.map(|row| row.map(|row| (row.published_at, row.last_attempt_at, row.claim_until))),
    );
    let directory = tempfile::tempdir().expect("queue diagnostic directory");
    match queue.dump(directory.path(), None, None).await {
        Ok(path) => {
            let jobs: serde_yaml::Value = serde_yaml::from_str(
                &std::fs::read_to_string(path).expect("read queue diagnostics"),
            )
            .expect("decode queue diagnostics");
            if let Some(jobs) = jobs.as_sequence() {
                for job in jobs {
                    eprintln!(
                        "worker timeout queue job: id={:?}, name={:?}, status={:?}",
                        job.get("id"),
                        job.get("name"),
                        job.get("status")
                    );
                }
            }
        }
        Err(error) => eprintln!("worker timeout queue inspection failed: {error}"),
    }
    if ctx.db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
        let activity = ctx.db.query_one_raw(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT COALESCE(jsonb_agg(jsonb_build_object('pid', pid, 'state', state, 'wait_type', wait_event_type, 'wait', wait_event, 'blockers', pg_blocking_pids(pid))), '[]'::jsonb) AS activity FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid()",
        )).await.map(|row| row.map(|row| row.try_get::<serde_json::Value>("", "activity")));
        eprintln!("worker timeout database activity: {activity:?}");
    }
}

pub(crate) async fn queue_for_tag(
    ctx: &mut AppContext,
    tag: String,
) -> Arc<loco_rs::bgworker::Queue> {
    let mode = loco_rs::boot::StartMode::WorkerOnly { tags: vec![tag] };
    yorishiro::workers::start::configure(&mut ctx.config, &mode)
        .expect("configure production worker role");
    let queue = loco_rs::bgworker::create_queue_provider(&ctx.config)
        .await
        .expect("create worker queue")
        .expect("background queue mode");
    queue.setup().await.expect("set up worker queue");
    ctx.queue_provider = Some(queue.clone());
    let boot = loco_rs::boot::run_app::<App>(&mode, ctx.clone())
        .await
        .expect("boot production worker through Loco");
    *ctx = boot.app_context;
    queue
}

/// Registers a shared-target consumer through Loco without starting its loop.
pub(crate) async fn shared_target_queue(ctx: &mut AppContext) -> Arc<loco_rs::bgworker::Queue> {
    target_queue(ctx, WorkerTarget::Shared).await
}

pub(crate) async fn target_queue(
    ctx: &mut AppContext,
    target: WorkerTarget,
) -> Arc<loco_rs::bgworker::Queue> {
    queue_for_tag(ctx, target.queue()).await
}

#[cfg(feature = "enterprise")]
pub(crate) async fn job_target_queue(
    ctx: &mut AppContext,
    target: WorkerTarget,
) -> Arc<loco_rs::bgworker::Queue> {
    queue_for_tag(ctx, target.job_tag()).await
}

/// Creates the `note` schema and one entity per title through REST, then waits for the real embedding worker to embed each.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn embedded_notes(
    request: &loco_rs::TestServer,
    ctx: &AppContext,
    setup: &crate::requests::fixtures::TestTenant,
    titles: &[&str],
) -> Vec<Uuid> {
    let auth = format!("Bearer {}", setup.api_key);
    request
        .post("/api/schemas")
        .add_header("Authorization", &auth)
        .add_header("x-workspace-id", setup.workspace_id.to_string())
        .json(&serde_json::json!({
            "name": "note",
            "entity_types": { "note": { "fields": {
                "title": { "type": "string", "required": true, "x-embed": true }
            } } }
        }))
        .await
        .assert_status(axum::http::StatusCode::CREATED);
    let mut ids = Vec::new();
    for title in titles {
        let created = request
            .post("/api/entities")
            .add_header("Authorization", &auth)
            .add_header("x-workspace-id", setup.workspace_id.to_string())
            .json(&serde_json::json!({
                "schema_name": "note", "entity_type": "note", "data": { "title": title }
            }))
            .await;
        created.assert_status(axum::http::StatusCode::CREATED);
        ids.push(
            created
                .json::<yorishiro::models::entity_entities::EntityRecord>()
                .id,
        );
    }
    wait_embedded(ctx, setup.workspace_id, titles.len() as u64).await;
    ids
}

/// Waits until the real embedding worker has stored `count` document vectors for the workspace.
pub(crate) async fn wait_embedded(ctx: &AppContext, workspace_id: Uuid, count: u64) {
    use sea_orm::{ColumnTrait, PaginatorTrait, QueryFilter};
    use yorishiro::models::_entities::entity_embeddings::{Column, Entity};
    wait_until("document embeddings", Duration::from_secs(15), || async {
        (Entity::find()
            .filter(Column::WorkspaceId.eq(workspace_id))
            .filter(Column::Embedding.is_not_null())
            .count(&ctx.db)
            .await
            .expect("count embeddings")
            == count)
            .then_some(())
    })
    .await;
}
