//! Tests for the embedding sync worker.

mod conflict {
    use std::panic::AssertUnwindSafe;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use futures::FutureExt;
    use loco_rs::app::{AppContext, Hooks};
    use loco_rs::bgworker::{self, BackgroundWorker, JobStatus};
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use tokio::sync::{Notify, Semaphore};
    use uuid::Uuid;
    use yorishiro::App;
    use yorishiro::models::_entities::{
        api_events, queue_job_dispatch_outbox as outbox, workspace_workspaces,
    };
    use yorishiro::models::queue_job_lifecycles::{Entity, LifecycleStatus};
    use yorishiro::models::{entity_entities, schema_schemas};
    use yorishiro::services::embedding::EmbeddingProvider;
    use yorishiro::workers::embedding_sync::{EmbeddingSyncArgs, EmbeddingSyncWorker};
    use yorishiro::workers::target::WorkerTarget;

    use crate::http_stub::HttpStub;
    use crate::requests::fixtures::{TestTenant, insert_entity};
    use crate::requests::jobs::{try_wait_until, wait_until};
    use crate::requests::{boot_request, boot_request_with};

    /// A shared-target queue booted on its own worker context, with the dump directory used to observe it.
    struct QueueHarness {
        queue: Arc<bgworker::Queue>,
        ctx: AppContext,
        directory: tempfile::TempDir,
        runner: Option<tokio::task::JoinHandle<loco_rs::Result<()>>>,
    }

    impl QueueHarness {
        async fn new(mut ctx: AppContext) -> Self {
            let queue = crate::requests::jobs::shared_target_queue(&mut ctx).await;
            Self {
                queue,
                ctx,
                directory: tempfile::tempdir().unwrap(),
                runner: None,
            }
        }

        async fn lane(ctx: AppContext) -> Self {
            let mut harness = Self::new(ctx).await;
            harness.run();
            harness
        }

        fn run(&mut self) {
            let running = self.queue.clone();
            self.runner = Some(tokio::spawn(async move {
                running.run(vec![WorkerTarget::Shared.tag()]).await
            }));
        }

        async fn jobs(&self) -> Vec<bgworker::Job> {
            let dump = self
                .queue
                .dump(self.directory.path(), None, None)
                .await
                .unwrap();
            serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap()
        }

        /// Waits until the queue dump yields a value through `find`.
        async fn wait_jobs<T>(
            &self,
            what: &str,
            timeout: Duration,
            find: impl Fn(&[bgworker::Job]) -> Option<T> + Send + Sync,
        ) -> T {
            let find = &find;
            wait_until(what, timeout, || async move { find(&self.jobs().await) }).await
        }

        async fn owned_statuses(&self, ids: &[String]) -> Vec<(String, JobStatus)> {
            self.jobs()
                .await
                .into_iter()
                .filter(|job| ids.contains(&job.id))
                .map(|job| (job.id, job.status))
                .collect()
        }

        async fn owned_count(&self, ids: &[String], status: Option<Vec<JobStatus>>) -> usize {
            self.owned_statuses(ids)
                .await
                .into_iter()
                .filter(|(_, found)| status.as_ref().is_none_or(|wanted| wanted.contains(found)))
                .count()
        }

        async fn enqueue(&self, workspace_id: Uuid, entity_id: Uuid) -> (Uuid, String) {
            enqueue(&self.ctx, workspace_id, entity_id).await;
            let db = &self.ctx.db;
            wait_until(
                "production relay to publish the lifecycle",
                Duration::from_secs(10),
                || async move {
                    let rows = outbox::Entity::find()
                        .filter(outbox::Column::WorkspaceId.eq(workspace_id))
                        .all(db)
                        .await
                        .expect("read this workspace's durable dispatches");
                    let row = rows.iter().find(|row| {
                        row.payload["entity_id"] == entity_id.to_string()
                            && row.published_at.is_some()
                    })?;
                    let lifecycle_id = row.lifecycle_id;
                    let lifecycle = Entity::find_by_id(lifecycle_id)
                        .one(db)
                        .await
                        .expect("read published lifecycle")
                        .expect("published lifecycle exists");
                    Some((
                        lifecycle_id,
                        lifecycle
                            .provider_job_id
                            .expect("relay records provider job ID"),
                    ))
                },
            )
            .await
        }

        /// Drains the worker and closes the queue, then reports the test body's panic ahead of any teardown failure.
        async fn finish<T>(self, outcome: std::thread::Result<T>) -> T {
            App::on_shutdown(&self.ctx).await;
            let shutdown = self.queue.shutdown();
            let joined = match self.runner {
                Some(runner) => Some(tokio::time::timeout(Duration::from_secs(10), runner).await),
                None => None,
            };
            let closed = self.queue.close().await;
            let value = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            shutdown.expect("shut down embedding queue");
            if let Some(joined) = joined {
                joined
                    .expect("embedding workers drain before timeout")
                    .expect("embedding worker task joins")
                    .expect("embedding worker run succeeds");
            }
            closed.expect("close embedding queue");
            value
        }
    }

    fn lifecycle_id(job: &bgworker::Job) -> Uuid {
        serde_json::from_value(job.data["lifecycle_id"].clone()).unwrap()
    }

    fn entity_job<'a>(
        jobs: &'a [bgworker::Job],
        entity_id: Uuid,
        status: &JobStatus,
    ) -> Option<&'a bgworker::Job> {
        jobs.iter()
            .find(|job| job.data["entity_id"] == entity_id.to_string() && job.status == *status)
    }

    async fn enqueue(ctx: &AppContext, workspace_id: Uuid, entity_id: Uuid) {
        yorishiro::workers::embedding_sync::enqueue_for_class(
            ctx,
            crate::requests::fixtures::shared_sync_args(workspace_id, entity_id),
        )
        .await
        .expect("enqueue through production dispatch");
    }

    /// Enqueues one delivery and returns its lifecycle ID and arguments, for running the worker by hand.
    async fn enqueue_delivery(
        ctx: &AppContext,
        workspace_id: Uuid,
        entity_id: Uuid,
    ) -> (Uuid, EmbeddingSyncArgs) {
        enqueue(ctx, workspace_id, entity_id).await;
        let delivery = outbox::Entity::find()
            .filter(outbox::Column::WorkspaceId.eq(workspace_id))
            .all(&ctx.db)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.payload["entity_id"] == entity_id.to_string())
            .unwrap();
        (
            delivery.id,
            serde_json::from_value(delivery.payload).unwrap(),
        )
    }

    async fn lifecycle(
        ctx: &AppContext,
        id: Uuid,
    ) -> yorishiro::models::_entities::queue_job_lifecycles::Model {
        Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap()
    }

    async fn embedded_entity(ctx: &AppContext, id: Uuid) -> entity_entities::Model {
        entity_entities::Entity::find_by_id(id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
    }

    #[derive(Clone, Copy)]
    enum FailureKind {
        Busy,
        Unreachable,
        InvalidVector,
        TooLong,
        Rejected,
        ServerError,
        WrongWidth,
    }

    impl FailureKind {
        /// The reason the worker must record for a provider failing this way.
        fn expected_reason(self) -> &'static str {
            match self {
                Self::Busy => "rate_limited",
                Self::Unreachable | Self::ServerError => "provider_unavailable",
                Self::InvalidVector | Self::WrongWidth => "dimension_mismatch",
                Self::TooLong => "context_length_exceeded",
                Self::Rejected => "provider_rejected",
            }
        }
    }

    type Body = serde_json::Value;

    /// An OpenAI-compatible provider whose `/embeddings` endpoint answers through `handler`.
    async fn stub_provider<F, Fut, R>(
        model: &str,
        width: usize,
        handler: F,
    ) -> (Arc<dyn EmbeddingProvider>, HttpStub)
    where
        F: Fn(Body) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = R> + Send,
        R: IntoResponse + 'static,
    {
        let server = HttpStub::start(axum::Router::new().route(
            "/embeddings",
            axum::routing::post(move |axum::Json(body): axum::Json<Body>| handler(body)),
        ))
        .await;
        let provider = Arc::new(crate::http_stub::openai_provider(&server.url, model, width));
        (provider, server)
    }

    fn vectors(body: &Body, value: f32, width: usize) -> axum::Json<Body> {
        crate::http_stub::embeddings(body, |_| vec![value; width])
    }

    async fn failing_provider(kind: FailureKind) -> (Arc<dyn EmbeddingProvider>, HttpStub) {
        const MODEL: &str = "failure-http-test";
        match kind {
            FailureKind::Busy => {
                stub_provider(MODEL, 768, |_| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [("Retry-After", "1")],
                        "private provider diagnostic",
                    )
                })
                .await
            }
            FailureKind::TooLong | FailureKind::Rejected => {
                let reason = if matches!(kind, FailureKind::TooLong) {
                    "request (82627 tokens) exceeds the available context size (32768 tokens)"
                } else {
                    "unsupported parameter"
                };
                stub_provider(MODEL, 768, move |_| async move {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"error": {"message": reason}})),
                    )
                })
                .await
            }
            FailureKind::ServerError => {
                stub_provider(MODEL, 768, |_| async {
                    (StatusCode::BAD_GATEWAY, "context deadline exceeded")
                })
                .await
            }
            FailureKind::WrongWidth => {
                stub_provider(MODEL, 768, |body| async move { vectors(&body, 0.5, 767) }).await
            }
            FailureKind::Unreachable => {
                let server = HttpStub::raw("not an HTTP response\r\n\r\n".into()).await;
                let provider = crate::http_stub::openai_provider(&server.url, MODEL, 768);
                (Arc::new(provider), server)
            }
            FailureKind::InvalidVector => {
                stub_provider(MODEL, 768, |body| async move { vectors(&body, 0.0, 768) }).await
            }
        }
    }

    async fn disabled_provider(ctx: &AppContext) -> Arc<dyn EmbeddingProvider> {
        let mut settings = ctx
            .config
            .settings::<yorishiro::data::settings::Settings>()
            .expect("deployment settings");
        settings.embedding = serde_json::from_value(serde_json::json!({
            "provider": "none", "dimensions": 768, "api_key": "",
            "send_dimensions_param": false, "local_model": "unused",
            "local_max_sequence_length": 512
        }))
        .expect("disabled embedding settings");
        yorishiro::services::embedding::build_embedding_provider(&settings)
            .await
            .expect("build disabled production provider")
    }

    /// Calls held at a provider, each released by one permit added to `release`.
    struct Gate {
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        entered: Notify,
        release: Semaphore,
        order: Mutex<Vec<String>>,
    }

    struct ActiveGuard<'a>(&'a AtomicUsize);

    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Gate {
        /// A 768-wide provider behind a gate; with `fail_first`, the first call answers 503.
        async fn start(
            model: &str,
            fail_first: bool,
        ) -> (Arc<Self>, Arc<dyn EmbeddingProvider>, HttpStub) {
            let state = Arc::new(Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Semaphore::new(0),
                order: Mutex::new(Vec::new()),
            });
            let observed = state.clone();
            let (provider, server) = stub_provider(model, 768, move |body| {
                let state = observed.clone();
                async move {
                    state.order.lock().unwrap().extend(
                        body["input"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|input| input.as_str().unwrap().to_owned()),
                    );
                    let call = state.calls.fetch_add(1, Ordering::SeqCst);
                    let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                    state.max_active.fetch_max(active, Ordering::SeqCst);
                    let _guard = ActiveGuard(&state.active);
                    state.entered.notify_waiters();
                    state.release.acquire().await.unwrap().forget();
                    if fail_first && call == 0 {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("Retry-After", "1")],
                            "private scripted provider failure",
                        )
                            .into_response();
                    }
                    vectors(&body, 1.0, 768).into_response()
                }
            })
            .await;
            (state, provider, server)
        }
    }

    /// Two contexts' providers share the aggregate counters and the gate.
    #[derive(Clone, Default)]
    struct Aggregate {
        active: Arc<AtomicUsize>,
        max_active: Arc<AtomicUsize>,
    }

    struct AggregateGatedProvider {
        local: Aggregate,
        aggregate: Aggregate,
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }

    impl Aggregate {
        fn enter(&self) -> ActiveGuard<'_> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            ActiveGuard(&self.active)
        }
    }

    impl AggregateGatedProvider {
        fn new(
            aggregate: &Aggregate,
            entered: &Arc<Semaphore>,
            release: &Arc<Semaphore>,
        ) -> Arc<Self> {
            Arc::new(Self {
                local: Aggregate::default(),
                aggregate: aggregate.clone(),
                entered: entered.clone(),
                release: release.clone(),
            })
        }

        async fn transport(self: &Arc<Self>) -> (Arc<dyn EmbeddingProvider>, HttpStub) {
            let observed = self.clone();
            stub_provider("aggregate-context-provider", 768, move |body| {
                let state = observed.clone();
                async move {
                    let _local_guard = state.local.enter();
                    let _aggregate_guard = state.aggregate.enter();
                    state.entered.add_permits(1);
                    state.release.acquire().await.unwrap().forget();
                    vectors(&body, 1.0, 768)
                }
            })
            .await
        }
    }

    /// Answers at once unless `gated`; a released permit returns, so it stays open afterwards.
    async fn vector_provider(
        width: usize,
        gated: bool,
    ) -> (
        Arc<dyn EmbeddingProvider>,
        HttpStub,
        Arc<Notify>,
        Arc<Semaphore>,
    ) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(usize::from(!gated)));
        let observed = entered.clone();
        let gate = release.clone();
        let (provider, server) = stub_provider("snapshot-http-provider", width, move |body| {
            let entered = observed.clone();
            let release = gate.clone();
            async move {
                entered.notify_one();
                let _permit = release.acquire().await.unwrap();
                vectors(&body, 1.0, width)
            }
        })
        .await;
        (provider, server, entered, release)
    }

    /// A new tenant's `note` entity, whose title is embedded when `embedded`.
    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn seed_note(
        request: &loco_rs::TestServer,
        ctx: &AppContext,
        embedded: bool,
    ) -> (Uuid, Uuid) {
        let tenant = TestTenant::new(request, ctx).await;
        let (name, title) = if embedded {
            ("note", "original")
        } else {
            ("plain", "not embedded")
        };
        let definition = serde_json::from_value(serde_json::json!({
            "name": name,
            "entity_types": { name: { "fields": {
                "title": { "type": "string", "required": true, "x-embed": embedded }
            } } }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            tenant.tenant_id,
            tenant.workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");
        let entity = insert_entity(
            &ctx.db,
            tenant.workspace_id,
            name,
            serde_json::json!({ "title": title }),
        )
        .await
        .expect("create entity");
        (tenant.workspace_id, entity.id)
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn seed(request: &loco_rs::TestServer, ctx: &AppContext) -> (Uuid, Uuid) {
        seed_note(request, ctx, true).await
    }

    async fn vector_rows(ctx: &AppContext, entity_id: Uuid) -> i64 {
        use yorishiro::models::_entities::entity_embeddings::{Column, Entity};
        Entity::find()
            .filter(Column::EntityId.eq(entity_id))
            .count(&ctx.db)
            .await
            .expect("count vectors")
            .try_into()
            .expect("vector count fits i64")
    }

    #[tokio::test]
    async fn document_embedding_renews_its_lease_while_the_provider_is_running() {
        use yorishiro::models::queue_job_lifecycles::{Admission, lease_duration};

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, _server, entered, release) = vector_provider(768, true).await;
            ctx.shared_store.insert(provider);
            let (id, args) = enqueue_delivery(&ctx, workspace_id, entity_id).await;
            let worker = EmbeddingSyncWorker::build(&ctx);
            let check_lease = async {
                tokio::time::timeout(Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                let initial_expiry = wait_until(
                    "document worker renews its lease",
                    Duration::from_secs(5),
                    || async {
                        let row = lifecycle(&ctx, id).await;
                        let expiry = row.start_at.unwrap() + lease_duration();
                        (row.lease_until.unwrap() > expiry).then_some(expiry)
                    },
                )
                .await;
                assert_eq!(
                    Entity::start_at(&ctx.db, id, initial_expiry).await.unwrap(),
                    Admission::Duplicate { attempt: 1 }
                );
                release.add_permits(1);
            };
            let (result, ()) = tokio::join!(worker.perform(args), check_lease);
            result.unwrap();
            let completed = lifecycle(&ctx, id).await;
            assert_eq!(completed.status, LifecycleStatus::Completed.as_db_str());
            assert!(completed.lease_until.is_none());
            assert!(
                !Entity::renew_at(&ctx.db, id, 1, chrono::Utc::now().fixed_offset())
                    .await
                    .unwrap()
            );
        })
        .await;
    }

    #[tokio::test]
    async fn provider_failure_cannot_publish_after_its_lease_is_reclaimed() {
        use yorishiro::models::queue_job_lifecycles::Admission;

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (gate, provider, _server) = Gate::start("error-then-success-provider", true).await;
            ctx.shared_store.insert(provider);
            let (id, args) = enqueue_delivery(&ctx, workspace_id, entity_id).await;
            let worker = EmbeddingSyncWorker::build(&ctx);
            let reclaim = async {
                tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                    .await
                    .unwrap();
                let now = chrono::Utc::now().fixed_offset()
                    + yorishiro::models::queue_job_lifecycles::lease_duration()
                    + chrono::Duration::minutes(1);
                assert_eq!(
                    Entity::start_at(&ctx.db, id, now).await.unwrap(),
                    Admission::Recovered { attempt: 2 }
                );
                gate.release.add_permits(1);
            };
            let ((), result) = tokio::join!(reclaim, worker.perform(args));
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("active queue lease")
            );
            let row = lifecycle(&ctx, id).await;
            assert_eq!(row.attempt, 2);
            assert_eq!(row.status, LifecycleStatus::Running.as_db_str());
            let entity = embedded_entity(&ctx, entity_id).await;
            assert_eq!(entity.embedding_result_failed, None);
        })
        .await;
    }

    #[tokio::test]
    async fn failed_admission_leaves_the_lifecycle_for_redelivery() {
        use sea_orm::ConnectionTrait;

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (id, args) = enqueue_delivery(&ctx, workspace_id, entity_id).await;
            // Direct write (c): the trigger fails the admission update.
            if ctx.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite {
                ctx.db
                    .execute_unprepared(
                        "CREATE TRIGGER fail_admission BEFORE UPDATE OF status ON queue_job_lifecycles \
                         WHEN NEW.status = 'running' BEGIN \
                         SELECT RAISE(FAIL, 'test admission failure'); END",
                    )
                    .await
                    .unwrap();
            } else {
                ctx.db
                    .execute_unprepared(
                        "CREATE FUNCTION fail_admission() RETURNS trigger AS $$ \
                         BEGIN IF NEW.status = 'running' THEN \
                         RAISE EXCEPTION 'test admission failure'; END IF; \
                         RETURN NEW; END; $$ LANGUAGE plpgsql",
                    )
                    .await
                    .unwrap();
                ctx.db
                    .execute_unprepared(
                        "CREATE TRIGGER fail_admission BEFORE UPDATE OF status ON queue_job_lifecycles \
                         FOR EACH ROW EXECUTE FUNCTION fail_admission()",
                    )
                    .await
                    .unwrap();
            }

            let worker = EmbeddingSyncWorker::build(&ctx);
            assert!(worker.perform(args).await.is_err());

            let row = lifecycle(&ctx, id).await;
            assert_eq!(row.status, LifecycleStatus::Queued.as_db_str());
            assert_eq!(row.attempt, 0);
            assert!(row.admitted_at.is_none());
        })
        .await;
    }

    #[tokio::test]
    async fn provider_failures_are_terminal_and_do_not_requeue() {
        for kind in [
            FailureKind::Busy,
            FailureKind::Unreachable,
            FailureKind::InvalidVector,
            FailureKind::TooLong,
            FailureKind::Rejected,
            FailureKind::ServerError,
            FailureKind::WrongWidth,
        ] {
            boot_request::<App, _, _>(|request, ctx| async move {
                let (workspace_id, entity_id) = seed(&request, &ctx).await;
                let (provider, _server) = failing_provider(kind).await;
                ctx.shared_store.insert(provider);
                let mut harness = QueueHarness::new(ctx.clone()).await;
                enqueue(&ctx, workspace_id, entity_id).await;
                harness.run();
                let outcome = AssertUnwindSafe(async {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let failed_job = harness
                            .wait_jobs(
                                "provider failure to be recorded",
                                Duration::from_secs(10),
                                |jobs| {
                                    let owned: Vec<_> = jobs
                                        .iter()
                                        .filter(|job| {
                                            job.data["entity_id"] == entity_id.to_string()
                                                && job.data["workspace_id"]
                                                    == workspace_id.to_string()
                                        })
                                        .collect();
                                    owned.iter().any(|job| job.status == JobStatus::Failed).then(
                                        || {
                                            assert_eq!(
                                                owned.len(),
                                                1,
                                                "provider failure must not requeue"
                                            );
                                            lifecycle_id(owned[0])
                                        },
                                    )
                                },
                            )
                            .await;
                        let row = lifecycle(&ctx, failed_job).await;
                        assert_eq!(row.status, LifecycleStatus::Failed.as_db_str());
                        assert!(row.error.is_some());
                        let entity = embedded_entity(&ctx, entity_id).await;
                        assert_eq!(entity.embedding_result_failed, Some(true));
                        assert_eq!(
                            entity.embedding_result_error.as_deref(),
                            Some(kind.expected_reason())
                        );
                        assert!(entity.embedding_result_failed_at.is_some());
                        assert_eq!(
                            entity.embedding_result_token.as_deref(),
                            Some(entity.embedding_sync_token.as_str())
                        );
                        let dispatch = outbox::Entity::find_by_id(failed_job)
                            .one(&ctx.db)
                            .await
                            .unwrap()
                            .unwrap();
                        assert!(dispatch.published_at.is_some());
                        let trail = api_events::Entity::find()
                            .filter(api_events::Column::JobId.eq(failed_job))
                            .filter(api_events::Column::Outcome.eq("failed"))
                            .one(&ctx.db)
                            .await
                            .unwrap()
                            .expect("the failed attempt is in the trail");
                        assert!(trail.resources.to_string().contains(&entity_id.to_string()));
                        assert!(trail.error_message.is_some());
                        if matches!(kind, FailureKind::InvalidVector) {
                            assert_eq!(
                                trail.error_message.as_deref(),
                                Some(
                                    "the embedding provider's output does not fit this workspace's configured model or dimensions"
                                )
                            );
                        }
                    })
                    .await
                    .expect("configured queue records provider failure");
                })
                .catch_unwind()
                .await;
                harness.finish(outcome).await;
            })
            .await;
        }
    }

    #[tokio::test]
    async fn three_document_worker_entries_share_the_installed_limiter() {
        boot_request_with::<App, _, _>(&[("queue.num_workers", 3.into())], |request, ctx| async move {
            let (workspace_id, first) = seed(&request, &ctx).await;
            let second = insert_entity(&ctx.db, workspace_id, "note", serde_json::json!({"title":"second"}))
            .await
            .unwrap()
            .id;
            let third = insert_entity(&ctx.db, workspace_id, "note", serde_json::json!({"title":"third"}))
            .await
            .unwrap()
            .id;
            let (provider, transport, _server) = Gate::start("gated-test-provider", false).await;
            ctx.shared_store.insert(transport.clone());
            let harness = QueueHarness::lane(ctx).await;
            let ctx = harness.ctx.clone();
            let ids = [first, second, third];
            let mut lifecycle_ids = Vec::new();
            let mut queue_ids = Vec::new();
            for entity_id in ids {
                let (lifecycle_id, queue_id) = harness.enqueue(workspace_id, entity_id).await;
                lifecycle_ids.push(lifecycle_id);
                queue_ids.push(queue_id);
            }
            let calls = &provider.calls;
            wait_until(
                "first provider call to enter",
                Duration::from_secs(10),
                || async move { (calls.load(Ordering::SeqCst) != 0).then_some(()) },
            )
            .await;
            let observation = &harness;
            let queue_ids_ref = &queue_ids;
            let processing = try_wait_until(Duration::from_secs(5), || async move {
                let count = observation
                    .owned_count(queue_ids_ref, Some(vec![JobStatus::Processing]))
                    .await;
                (count == 3).then_some(count)
            })
            .await;
            let Some(processing) = processing else {
                panic!(
                    "expected all 3 owned jobs processing: timed out; jobs={:?}, provider calls={}, active={}, max_active={}",
                    harness.owned_statuses(&queue_ids).await,
                    provider.calls.load(Ordering::SeqCst),
                    provider.active.load(Ordering::SeqCst),
                    provider.max_active.load(Ordering::SeqCst),
                );
            };
            assert_eq!(processing, 3);
            assert_eq!(provider.active.load(Ordering::SeqCst), 1);
            assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
            let rows = Entity::find()
                .filter(yorishiro::models::queue_job_lifecycles::Column::Id.is_in(lifecycle_ids.clone()))
                .all(&ctx.db)
                .await
                .expect("read lifecycles");
            let in_status = |status: LifecycleStatus| {
                rows.iter()
                    .filter(|row| {
                        lifecycle_ids.contains(&row.id) && row.status == status.as_db_str()
                    })
                    .count()
            };
            assert_eq!(in_status(LifecycleStatus::Running), 1);
            assert_eq!(in_status(LifecycleStatus::Queued), 2);
            assert_eq!(in_status(LifecycleStatus::Failed), 0);
            assert_eq!(harness.owned_count(&queue_ids, None).await, 3);
            provider.release.add_permits(3);
            let lifecycle_ids_ref = &lifecycle_ids;
            let db = &ctx.db;
            wait_until(
                "all queued jobs to complete",
                Duration::from_secs(10),
                || async move {
                    let done = Entity::find()
                        .filter(yorishiro::models::queue_job_lifecycles::Column::Id.is_in(lifecycle_ids_ref.clone()))
                        .all(db)
                        .await
                        .unwrap()
                        .into_iter()
                        .filter(|row| {
                            lifecycle_ids_ref.contains(&row.id)
                                && row.status == LifecycleStatus::Completed.as_db_str()
                        })
                        .count();
                    (done == 3).then_some(())
                },
            )
            .await;
            assert_eq!(provider.calls.load(Ordering::SeqCst), 3);
            assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
            assert_eq!(vector_rows(&ctx, first).await, 1);
            assert_eq!(vector_rows(&ctx, second).await, 1);
            assert_eq!(vector_rows(&ctx, third).await, 1);
            harness.finish(Ok(())).await;
        })
        .await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "controlled document and query deliveries share one limiter and verify admission order before draining workers"
    )]
    async fn document_and_query_workers_share_fifo_embedding_admission() {
        boot_request_with::<App, _, _>(&[("queue.num_workers", 2.into())], |request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, transport, _server) = Gate::start("mixed-test-provider", false).await;
            ctx.shared_store.insert(transport);
            let mut harness = QueueHarness::new(ctx.clone()).await;
            enqueue(&ctx, workspace_id, entity_id).await;
            let published = AssertUnwindSafe(harness.wait_jobs(
                "production relay to publish the document",
                Duration::from_secs(10),
                |jobs| {
                    jobs.iter()
                        .any(|job| job.data["entity_id"] == entity_id.to_string())
                        .then_some(())
                },
            ))
            .catch_unwind()
            .await;
            if published.is_err() {
                harness.finish(published).await;
                return;
            }
            harness.run();
            let outcome = AssertUnwindSafe(async {
                let active = &provider.active;
                wait_until(
                    "document to acquire the provider first",
                    Duration::from_secs(1),
                    || async move { (active.load(Ordering::SeqCst) == 1).then_some(()) },
                )
                .await;
                let tenant_id = workspace_workspaces::Entity::find_by_id(workspace_id)
                    .one(&ctx.db)
                    .await
                    .unwrap()
                    .unwrap()
                    .tenant_id;
                let query_ctx = ctx.clone();
                let mut query = tokio::spawn(async move {
                    yorishiro::workers::query_embedding::embed_query(
                        &query_ctx,
                        tenant_id,
                        workspace_id,
                        "alpha",
                    )
                    .await
                });
                let (query_ref, observed) = (&query, &harness);
                let request_id = try_wait_until(Duration::from_secs(10), || async move {
                    if query_ref.is_finished() {
                        return Some(None);
                    }
                    let jobs = observed.jobs().await;
                    let job = jobs.iter().find(|job| {
                        job.data["workspace_id"] == workspace_id.to_string()
                            && job.data.get("request_id").is_some()
                            && job.status == JobStatus::Processing
                    })?;
                    Some(Some(
                        serde_json::from_value::<Uuid>(job.data["request_id"].clone()).unwrap(),
                    ))
                })
                .await;
                let request_id = match request_id {
                    Some(Some(id)) => id,
                    Some(None) => panic!(
                        "query caller finished before its delivery was observed processing: {:?}",
                        (&mut query).await
                    ),
                    None => {
                        let dump = harness
                            .queue
                            .dump(harness.directory.path(), None, None)
                            .await
                            .unwrap();
                        panic!("query delivery was not observed processing: timed out; caller_finished={}; queue={}", query.is_finished(), std::fs::read_to_string(dump).unwrap());
                    }
                };
                assert_eq!(provider.active.load(Ordering::SeqCst), 1);
                assert_eq!(provider.order.lock().unwrap().len(), 1);
                assert!(provider.order.lock().unwrap()[0].contains("original"));
                provider.release.add_permits(1);
                let order = &provider.order;
                wait_until(
                    "query to be admitted after the document",
                    Duration::from_secs(1),
                    || async move { (order.lock().unwrap().len() >= 2).then_some(()) },
                )
                .await;
                let inputs = provider.order.lock().unwrap().clone();
                assert_eq!(inputs.len(), 2);
                assert!(inputs[0].contains("original"));
                assert_eq!(inputs[1], "alpha");
                provider.release.add_permits(1);
                let document_id = harness
                    .wait_jobs(
                        "both actual queue deliveries to complete",
                        Duration::from_secs(10),
                        |jobs| {
                            let document = entity_job(jobs, entity_id, &JobStatus::Completed);
                            let query = jobs.iter().any(|job| {
                                job.data["request_id"] == request_id.to_string()
                                    && job.status == JobStatus::Completed
                            });
                            document.filter(|_| query).map(lifecycle_id)
                        },
                    )
                    .await;
                assert_eq!(
                    lifecycle(&ctx, document_id).await.status,
                    LifecycleStatus::Completed.as_db_str()
                );
                assert_eq!(query.await.unwrap().unwrap().vector.len(), 768);
                assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
            })
            .catch_unwind()
            .await;
            provider.release.add_permits(2);
            harness.finish(outcome).await;
        })
        .await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one running worker observes a provider error and then proves the original limiter admits the next delivery"
    )]
    async fn provider_error_releases_real_worker_permit_without_replacement() {
        boot_request_with::<App, _, _>(
            &[("queue.num_workers", 2.into())],
            |request, ctx| async move {
                let (workspace_id, entity_id) = seed(&request, &ctx).await;
                let (provider, transport, _server) =
                    Gate::start("error-then-success-provider", true).await;
                ctx.shared_store.insert(transport);
                let mut harness = QueueHarness::new(ctx.clone()).await;
                enqueue(&ctx, workspace_id, entity_id).await;
                let observed = &harness;
                let published = try_wait_until(Duration::from_secs(10), || async move {
                    observed
                        .jobs()
                        .await
                        .iter()
                        .find(|job| {
                            job.data["entity_id"] == entity_id.to_string()
                                && job.data["workspace_id"] == workspace_id.to_string()
                        })
                        .map(lifecycle_id)
                })
                .await;
                let Some(failed_id) = published else {
                    harness.finish(Ok(())).await;
                    panic!("production relay did not publish the first delivery");
                };
                harness.run();
                let outcome = AssertUnwindSafe(async {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let active = &provider.active;
                        wait_until(
                            "first delivery to acquire the embedding permit",
                            Duration::from_secs(1),
                            || async move { (active.load(Ordering::SeqCst) == 1).then_some(()) },
                        )
                        .await;
                        enqueue(&ctx, workspace_id, entity_id).await;
                        let waiting_id = harness
                            .wait_jobs(
                                "the second delivery to be published",
                                Duration::from_secs(10),
                                |jobs| {
                                    jobs.iter()
                                        .find(|job| {
                                            job.data["entity_id"] == entity_id.to_string()
                                                && job.data["workspace_id"]
                                                    == workspace_id.to_string()
                                                && job.data["lifecycle_id"] != failed_id.to_string()
                                        })
                                        .map(lifecycle_id)
                                },
                            )
                            .await;
                        harness
                            .wait_jobs(
                                "both deliveries to be processing behind one provider permit",
                                Duration::from_secs(10),
                                |jobs| {
                                    let processing = jobs
                                        .iter()
                                        .filter(|job| {
                                            [failed_id.to_string(), waiting_id.to_string()]
                                                .contains(
                                                    &job.data["lifecycle_id"]
                                                        .as_str()
                                                        .unwrap_or_default()
                                                        .to_owned(),
                                                )
                                                && job.status == JobStatus::Processing
                                        })
                                        .count();
                                    (processing == 2 && active.load(Ordering::SeqCst) == 1)
                                        .then_some(())
                                },
                            )
                            .await;
                        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
                        provider.release.add_permits(1);
                        let app = &ctx;
                        wait_until(
                            "the first delivery's lifecycle to fail",
                            Duration::from_secs(10),
                            || async move {
                                let row = lifecycle(app, failed_id).await;
                                if row.status == LifecycleStatus::Failed.as_db_str() {
                                    assert!(row.error.is_some_and(
                                        |error| error.contains("HTTP 503")
                                            && !error.contains("private scripted provider failure")
                                    ));
                                    Some(())
                                } else {
                                    None
                                }
                            },
                        )
                        .await;
                        provider.release.add_permits(1);
                        harness
                            .wait_jobs(
                                "the failed and waiting deliveries to reach their final states",
                                Duration::from_secs(10),
                                |jobs| {
                                    let reached = |id: Uuid, status: JobStatus| {
                                        jobs.iter().any(|job| {
                                            job.data["lifecycle_id"] == id.to_string()
                                                && job.status == status
                                        })
                                    };
                                    (reached(failed_id, JobStatus::Failed)
                                        && reached(waiting_id, JobStatus::Completed))
                                    .then_some(())
                                },
                            )
                            .await;
                        let row = lifecycle(&ctx, waiting_id).await;
                        assert_eq!(row.status, LifecycleStatus::Completed.as_db_str());
                        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
                        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
                    })
                    .await
                    .expect("failed delivery releases the permit to the next actual worker");
                })
                .catch_unwind()
                .await;
                provider.release.add_permits(2);
                harness.finish(outcome).await;
            },
        )
        .await;
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn run_backend_admission_scenario_inner(
        request: &loco_rs::TestServer,
        harness: &QueueHarness,
        provider: Arc<Gate>,
    ) {
        let (workspace_id, first) = seed(request, &harness.ctx).await;
        let second = insert_entity(
            &harness.ctx.db,
            workspace_id,
            "note",
            serde_json::json!({"title":"second"}),
        )
        .await
        .unwrap();
        let mut ids = Vec::new();
        let mut queue_ids = Vec::new();
        for entity_id in [first, second.id] {
            let (id, queue_id) = harness.enqueue(workspace_id, entity_id).await;
            ids.push(id);
            queue_ids.push(queue_id);
        }
        let active = &provider.active;
        wait_until(
            "external provider to hold the first delivery",
            Duration::from_secs(5),
            || async move { (active.load(Ordering::SeqCst) == 1).then_some(()) },
        )
        .await;
        let observation = harness;
        let queue_ids_ref = &queue_ids;
        wait_until(
            "both owned deliveries to be processing",
            Duration::from_secs(5),
            || async move {
                (observation
                    .owned_count(queue_ids_ref, Some(vec![JobStatus::Processing]))
                    .await
                    >= 2)
                    .then_some(())
            },
        )
        .await;
        let rows = Entity::find()
            .filter(yorishiro::models::queue_job_lifecycles::Column::Id.is_in(ids.clone()))
            .all(&harness.ctx.db)
            .await
            .unwrap();
        assert_eq!(
            rows.iter()
                .filter(|r| ids.contains(&r.id) && r.status == LifecycleStatus::Running.as_db_str())
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|r| ids.contains(&r.id) && r.status == LifecycleStatus::Queued.as_db_str())
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|r| ids.contains(&r.id) && r.status == LifecycleStatus::Failed.as_db_str())
                .count(),
            0
        );
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
        assert_eq!(harness.owned_count(&queue_ids, None).await, 2);
        provider.release.add_permits(2);
        let ids_ref = &ids;
        let db = &harness.ctx.db;
        let completed = try_wait_until(Duration::from_secs(10), || async move {
            let rows = Entity::find()
                .filter(yorishiro::models::queue_job_lifecycles::Column::Id.is_in(ids_ref.clone()))
                .all(db)
                .await
                .unwrap();
            ids_ref
                .iter()
                .all(|id| {
                    rows.iter()
                        .any(|r| r.id == *id && r.status == LifecycleStatus::Completed.as_db_str())
                })
                .then_some(())
        })
        .await;
        let final_rows = Entity::find()
            .filter(yorishiro::models::queue_job_lifecycles::Column::Id.is_in(ids.clone()))
            .all(&harness.ctx.db)
            .await
            .unwrap();
        assert!(
            completed.is_some(),
            "owned lifecycles did not complete: {final_rows:?}; HTTP calls={}, active={}",
            provider.calls.load(Ordering::SeqCst),
            provider.active.load(Ordering::SeqCst),
        );
        assert_eq!(harness.owned_count(&queue_ids, None).await, 2);
        assert_eq!(final_rows.iter().filter(|r| ids.contains(&r.id)).count(), 2);
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn run_backend_admission_scenario(
        request: &loco_rs::TestServer,
        harness: QueueHarness,
        provider: Arc<Gate>,
    ) {
        let result = AssertUnwindSafe(run_backend_admission_scenario_inner(
            request, &harness, provider,
        ))
        .catch_unwind()
        .await;
        harness.finish(result).await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "two independently booted worker contexts must overlap provider calls to demonstrate their limits are not shared"
    )]
    async fn independently_booted_contexts_keep_independent_embedding_limits() {
        if !crate::require_sqlite_backend() {
            return;
        }
        let aggregate = Aggregate::default();
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let provider_a = AggregateGatedProvider::new(&aggregate, &entered, &release);
        boot_request_with::<App, _, _>(
            &[("queue.num_workers", 2.into())],
            |request, ctx_a| async move {
                if !crate::requests::uses_sqlite_queue(&ctx_a) {
                    return;
                }
                let (workspace, entity) = seed(&request, &ctx_a).await;
                let (transport, _server_a) = provider_a.transport().await;
                ctx_a.shared_store.insert(transport.clone());
                let harness_a = QueueHarness::lane(ctx_a).await;
                let cleanup_release_a = release.clone();
                let result = AssertUnwindSafe(async {
                    let (id_a, _) = harness_a.enqueue(workspace, entity).await;
                    let entered_ref = &entered;
                    wait_until(
                        "the provider to be entered",
                        Duration::from_secs(3),
                        || async move { (entered_ref.available_permits() != 0).then_some(()) },
                    )
                    .await;
                    tokio::time::timeout(Duration::from_secs(3), entered.acquire())
                        .await
                        .unwrap()
                        .unwrap()
                        .forget();
                    let provider_b = AggregateGatedProvider::new(&aggregate, &entered, &release);
                    let observed = aggregate.clone();
                    boot_request_with::<App, _, _>(
                        &[("queue.num_workers", 2.into())],
                        |request_b, ctx_b| async move {
                            let (workspace_b, entity_b) = seed(&request_b, &ctx_b).await;
                            let (transport, _server_b) = provider_b.transport().await;
                            ctx_b.shared_store.insert(transport.clone());
                            let harness_b = QueueHarness::lane(ctx_b).await;
                            let cleanup_release_b = release.clone();
                            let result_b = AssertUnwindSafe(async {
                                let (id_b, _) = harness_b.enqueue(workspace_b, entity_b).await;
                                let aggregate_ref = &observed;
                                wait_until(
                                    "both contexts to hold a provider call",
                                    Duration::from_secs(3),
                                    || async move {
                                        (aggregate_ref.active.load(Ordering::SeqCst) >= 2)
                                            .then_some(())
                                    },
                                )
                                .await;
                                release.add_permits(2);
                                let db_b = &harness_b.ctx.db;
                                wait_until(
                                    "the second context's lifecycle to complete",
                                    Duration::from_secs(5),
                                    || async move {
                                        (Entity::find_by_id(id_b)
                                            .one(db_b)
                                            .await
                                            .unwrap()
                                            .unwrap()
                                            .status
                                            == LifecycleStatus::Completed.as_db_str())
                                        .then_some(())
                                    },
                                )
                                .await;
                                assert_eq!(provider_b.local.max_active.load(Ordering::SeqCst), 1);
                            })
                            .catch_unwind()
                            .await;
                            cleanup_release_b.add_permits(2);
                            harness_b.finish(result_b).await;
                        },
                    )
                    .await;
                    let db_a = &harness_a.ctx.db;
                    wait_until(
                        "the first context's lifecycle to complete",
                        Duration::from_secs(5),
                        || async move {
                            (Entity::find_by_id(id_a)
                                .one(db_a)
                                .await
                                .unwrap()
                                .unwrap()
                                .status
                                == LifecycleStatus::Completed.as_db_str())
                            .then_some(())
                        },
                    )
                    .await;
                    assert_eq!(provider_a.local.max_active.load(Ordering::SeqCst), 1);
                    assert_eq!(aggregate.max_active.load(Ordering::SeqCst), 2);
                })
                .catch_unwind()
                .await;
                cleanup_release_a.add_permits(2);
                harness_a.finish(result).await;
            },
        )
        .await;
    }

    #[tokio::test]
    async fn configured_queue_deliveries_wait_for_embedding_capacity() {
        boot_request_with::<App, _, _>(
            &[("queue.num_workers", 2.into())],
            |request, ctx| async move {
                let (provider, transport, _server) =
                    Gate::start("gated-test-provider", false).await;
                ctx.shared_store.insert(transport.clone());
                run_backend_admission_scenario(&request, QueueHarness::lane(ctx).await, provider)
                    .await;
            },
        )
        .await;
    }

    #[tokio::test]
    async fn no_content_and_disabled_provider_are_successful_noops() {
        for disabled in [false, true] {
            boot_request::<App, _, _>(|request, ctx| async move {
                let (workspace_id, entity_id) = seed_note(&request, &ctx, disabled).await;
                let (provider, _server, _, _) = vector_provider(768, false).await;
                ctx.shared_store.insert(if disabled {
                    disabled_provider(&ctx).await
                } else {
                    provider
                });
                let mut harness = QueueHarness::new(ctx.clone()).await;
                enqueue(&ctx, workspace_id, entity_id).await;
                harness.run();
                let outcome = AssertUnwindSafe(async {
                    let id = harness
                        .wait_jobs(
                            "configured queue to complete the no-op",
                            Duration::from_secs(10),
                            |jobs| {
                                entity_job(jobs, entity_id, &JobStatus::Completed).map(lifecycle_id)
                            },
                        )
                        .await;
                    let row = lifecycle(&ctx, id).await;
                    assert_eq!(row.status, LifecycleStatus::Completed.as_db_str());
                    assert_eq!(
                        row.error.as_deref(),
                        Some(if disabled {
                            "embedding provider explicitly disabled"
                        } else {
                            "entity has no x-embed content"
                        })
                    );
                })
                .catch_unwind()
                .await;
                harness.finish(outcome).await;
            })
            .await;
        }
    }

    /// A write during embedding cancels the stale delivery; a REST update queues current data.
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "the provider gate orders an entity edit between embedding and publication to verify the stale delivery is superseded"
    )]
    async fn a_write_during_embedding_supersedes_the_old_delivery() {
        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, _server, entered, release) = vector_provider(768, true).await;
            ctx.shared_store.insert(provider);
            let tenant_id = workspace_workspaces::Entity::find_by_id(workspace_id)
                .one(&ctx.db)
                .await
                .expect("read update workspace")
                .expect("update workspace")
                .tenant_id;
            let owner = crate::requests::fixtures::create_member(
                &request,
                &ctx,
                tenant_id,
                "embedding-update",
            )
            .await;
            crate::requests::fixtures::attach_managed_policy(
                &request,
                &ctx,
                tenant_id,
                owner.id,
                "AdministratorAccess",
            )
            .await;
            let write_key =
                crate::requests::fixtures::create_key(&ctx.db, workspace_id, Some(owner.id))
                    .await
                    .expect("create write key")
                    .plaintext;
            let mut harness = QueueHarness::new(ctx.clone()).await;
            enqueue(&ctx, workspace_id, entity_id).await;
            harness.run();
            let outcome = AssertUnwindSafe(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    entered.notified().await;
                    entity_entities::update(
                        &ctx.db,
                        workspace_id,
                        entity_entities::UpdateEntityInput {
                            provenance: None,
                            id: entity_id,
                            data: serde_json::json!({"title":"changed while embedding"}),
                            updated_by: None,
                            expected_updated_at: None,
                        },
                    )
                    .await
                    .unwrap();
                    release.add_permits(1);
                    let stale_id = harness
                        .wait_jobs(
                            "the stale delivery to be cancelled",
                            Duration::from_secs(10),
                            |jobs| {
                                entity_job(jobs, entity_id, &JobStatus::Completed).map(lifecycle_id)
                            },
                        )
                        .await;
                    assert_eq!(
                        lifecycle(&ctx, stale_id).await.status,
                        LifecycleStatus::Cancelled.as_db_str()
                    );
                    assert_eq!(
                        vector_rows(&ctx, entity_id).await,
                        0,
                        "the stale vector must not be stored"
                    );
                    let fresh_update = request
                        .put(&format!("/api/entities/{entity_id}"))
                        .add_header("Authorization", format!("Bearer {write_key}"))
                        .json(&serde_json::json!({"data": {"title": "current through REST"}}))
                        .await;
                    assert_eq!(
                        fresh_update.status_code(),
                        200,
                        "REST update: {}",
                        fresh_update.text()
                    );
                    entered.notified().await;
                    release.add_permits(1);
                    let fresh_id = harness
                        .wait_jobs(
                            "the REST update's delivery to complete",
                            Duration::from_secs(10),
                            |jobs| {
                                jobs.iter()
                                    .find(|job| {
                                        job.data["entity_id"] == entity_id.to_string()
                                            && job.data["lifecycle_id"] != stale_id.to_string()
                                            && job.status == JobStatus::Completed
                                    })
                                    .map(lifecycle_id)
                            },
                        )
                        .await;
                    assert_eq!(
                        lifecycle(&ctx, fresh_id).await.status,
                        LifecycleStatus::Completed.as_db_str()
                    );
                    assert_eq!(vector_rows(&ctx, entity_id).await, 1);
                })
                .await
                .expect("configured queue supersedes stale data and completes the REST update");
            })
            .catch_unwind()
            .await;
            release.add_permits(2);
            harness.finish(outcome).await;
        })
        .await;
    }

    /// An entity deleted while it is being embedded is the one zero-row outcome that is not a conflict: there is nothing left to embed.
    #[tokio::test]
    async fn an_entity_deleted_during_embedding_is_skipped_without_a_vector() {
        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, _server, entered, release) = vector_provider(768, true).await;
            ctx.shared_store.insert(provider);

            let mut harness = QueueHarness::new(ctx.clone()).await;
            enqueue(&ctx, workspace_id, entity_id).await;
            harness.run();
            let outcome = AssertUnwindSafe(async {
                tokio::time::timeout(Duration::from_secs(10), async {
                    tokio::join!(
                        async {
                            let id = harness
                                .wait_jobs(
                                    "the deleted entity's delivery to complete",
                                    Duration::from_secs(10),
                                    |jobs| {
                                        entity_job(jobs, entity_id, &JobStatus::Completed)
                                            .map(lifecycle_id)
                                    },
                                )
                                .await;
                            assert_eq!(
                                lifecycle(&ctx, id).await.status,
                                LifecycleStatus::Completed.as_db_str()
                            );
                            assert_eq!(vector_rows(&ctx, entity_id).await, 0);
                        },
                        async {
                            entered.notified().await;
                            entity_entities::delete(&ctx.db, workspace_id, entity_id)
                                .await
                                .unwrap();
                            release.add_permits(1);
                        }
                    );
                })
                .await
                .expect("configured queue skips the deleted entity");
            })
            .catch_unwind()
            .await;
            release.add_permits(1);
            harness.finish(outcome).await;
        })
        .await;
    }

    /// Structural failures are recorded as terminal lifecycle failures rather than completed jobs.
    #[tokio::test]
    async fn a_live_dimension_failure_is_not_marked_completed() {
        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (original_provider, _original_server, _, _) = vector_provider(768, false).await;
            let (provider, _server, _, _) = vector_provider(1024, false).await;
            ctx.shared_store.insert(original_provider.clone());

            let harness = QueueHarness::lane(ctx.clone()).await;
            let job = || crate::requests::fixtures::shared_sync_args(workspace_id, entity_id);
            // The real worker persists the original vector and stamps the workspace.
            yorishiro::workers::embedding_sync::enqueue_for_class(&ctx, job())
                .await
                .unwrap();
            crate::requests::jobs::wait_embedded(&ctx, workspace_id, 1).await;
            assert!(
                !crate::has_active_job(&ctx.db, "startup_reindex", workspace_id)
                    .await
                    .unwrap()
            );
            ctx.shared_store.insert(provider);
            yorishiro::workers::embedding_sync::enqueue_for_class(&ctx, job())
                .await
                .unwrap();
            let outcome = AssertUnwindSafe(async {
                let (observed, app) = (&harness, &ctx);
                let row = wait_until(
                    "configured queue to record the dimension failure",
                    Duration::from_secs(10),
                    || async move {
                        let jobs = observed.jobs().await;
                        let job = entity_job(&jobs, entity_id, &JobStatus::Failed)?;
                        let row = lifecycle(app, lifecycle_id(job)).await;
                        (row.status == LifecycleStatus::Failed.as_db_str() && row.error.is_some())
                            .then_some(row)
                    },
                )
                .await;
                assert_eq!(row.status, LifecycleStatus::Failed.as_db_str());
                assert!(row.error.is_some());
            })
            .catch_unwind()
            .await;
            harness.finish(outcome).await;
        })
        .await;
    }
}
