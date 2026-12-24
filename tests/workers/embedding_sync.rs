//! Tests for the embedding sync worker.

mod conflict {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::FutureExt;
    use loco_rs::app::AppContext;
    use loco_rs::bgworker::{self, BackgroundWorker};
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use tokio::sync::{Notify, Semaphore};
    use uuid::Uuid;
    use yorishiro::App;
    use yorishiro::models::_entities::{api_events, workspace_workspaces};
    use yorishiro::models::queue_job_lifecycles::{Entity, LifecycleStatus};
    use yorishiro::models::{entity_entities, schema_schemas};
    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };
    use yorishiro::workers::embedding_sync::{EmbeddingSyncArgs, EmbeddingSyncWorker, WorkerClass};
    use yorishiro::workers::target::WorkerTarget;

    use crate::requests::jobs::{try_wait_until, wait_until};
    use crate::requests::{boot_request, boot_request_with};

    struct BackendObservation(Arc<bgworker::Queue>);

    impl BackendObservation {
        async fn owned_statuses(&self, ids: &[String]) -> Vec<(String, bgworker::JobStatus)> {
            let directory = tempfile::tempdir().unwrap();
            let dump = self.0.dump(directory.path(), None, None).await.unwrap();
            let jobs: Vec<bgworker::Job> =
                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
            jobs.into_iter()
                .filter(|job| ids.contains(&job.id))
                .map(|job| (job.id, job.status))
                .collect()
        }

        async fn owned_count(
            &self,
            ids: &[String],
            status: Option<Vec<bgworker::JobStatus>>,
        ) -> usize {
            self.owned_statuses(ids)
                .await
                .into_iter()
                .filter(|(_, found)| status.as_ref().is_none_or(|wanted| wanted.contains(found)))
                .count()
        }
    }

    struct QueueHarness {
        queue: Arc<bgworker::Queue>,
        ctx: AppContext,
        observation: BackendObservation,
        runner: tokio::task::JoinHandle<loco_rs::Result<()>>,
    }

    impl QueueHarness {
        async fn lane(mut ctx: AppContext) -> Self {
            let queue = crate::requests::jobs::shared_target_queue(&mut ctx).await;
            let running = queue.clone();
            let runner =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            Self {
                observation: BackendObservation(queue.clone()),
                queue,
                ctx,
                runner,
            }
        }

        async fn enqueue(&self, workspace_id: Uuid, entity_id: Uuid) -> (Uuid, String) {
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &self.ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .expect("enqueue through production dispatch");
            let db = &self.ctx.db;
            wait_until(
                "production relay to publish the lifecycle",
                std::time::Duration::from_secs(10),
                || async move {
                    use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;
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

        async fn shutdown(self) {
            use loco_rs::app::Hooks;
            App::on_shutdown(&self.ctx).await;
            let shutdown = self.queue.shutdown();
            let joined =
                tokio::time::timeout(std::time::Duration::from_secs(10), self.runner).await;
            let closed = self.queue.close().await;
            shutdown.expect("shut down embedding queue");
            joined
                .expect("embedding workers drain before timeout")
                .expect("embedding worker task joins")
                .expect("embedding worker run succeeds");
            closed.expect("close embedding queue");
        }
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

    async fn failing_provider(
        kind: FailureKind,
    ) -> (Arc<dyn EmbeddingProvider>, crate::http_stub::HttpStub) {
        let server = match kind {
            FailureKind::Busy => {
                crate::http_stub::HttpStub::start(axum::Router::new().route(
                    "/embeddings",
                    axum::routing::post(|| async {
                        (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            [("Retry-After", "1")],
                            "private provider diagnostic",
                        )
                    }),
                ))
                .await
            }
            FailureKind::TooLong | FailureKind::Rejected => {
                let reason = if matches!(kind, FailureKind::TooLong) {
                    "request (82627 tokens) exceeds the available context size (32768 tokens)"
                } else {
                    "unsupported parameter"
                };
                crate::http_stub::HttpStub::start(axum::Router::new().route(
                    "/embeddings",
                    axum::routing::post(move || async move {
                        (
                            axum::http::StatusCode::BAD_REQUEST,
                            axum::Json(serde_json::json!({"error": {"message": reason}})),
                        )
                    }),
                ))
                .await
            }
            FailureKind::ServerError => {
                crate::http_stub::HttpStub::start(axum::Router::new().route(
                    "/embeddings",
                    axum::routing::post(|| async {
                        (
                            axum::http::StatusCode::BAD_GATEWAY,
                            "context deadline exceeded",
                        )
                    }),
                ))
                .await
            }
            FailureKind::WrongWidth => {
                crate::http_stub::HttpStub::start(axum::Router::new().route(
                    "/embeddings",
                    axum::routing::post(
                        |axum::Json(body): axum::Json<serde_json::Value>| async move {
                            let count = body["input"].as_array().map_or(1, Vec::len);
                            let data = (0..count)
                                .map(|index| serde_json::json!({"index": index, "embedding": vec![0.5_f32; 767]}))
                                .collect::<Vec<_>>();
                            axum::Json(serde_json::json!({"data": data}))
                        },
                    ),
                ))
                .await
            }
            FailureKind::Unreachable => {
                crate::http_stub::HttpStub::raw("not an HTTP response\r\n\r\n".into()).await
            }
            FailureKind::InvalidVector => {
                crate::http_stub::HttpStub::start(axum::Router::new().route(
                    "/embeddings",
                    axum::routing::post(
                        |axum::Json(body): axum::Json<serde_json::Value>| async move {
                            let count = body["input"].as_array().map_or(1, Vec::len);
                            let data = (0..count)
                                .map(
                                    |index| serde_json::json!({"index": index, "embedding": vec![0.0_f32; 768]}),
                                )
                                .collect::<Vec<_>>();
                            axum::Json(serde_json::json!({"data": data}))
                        },
                    ),
                ))
                .await
            }
        };
        let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: server.url.clone(),
            api_key: "test-key".into(),
            model: "failure-http-test".into(),
            dimensions: 768,
            send_dimensions_param: false,
            query_instruction: String::new(),
            document_prefix: String::new(),
        }));
        (provider, server)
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

    struct GatedProvider {
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        entered: Notify,
        release: Semaphore,
        width: usize,
    }

    struct AggregateGatedProvider {
        active: AtomicUsize,
        max_active: AtomicUsize,
        aggregate: Arc<AtomicUsize>,
        aggregate_max: Arc<AtomicUsize>,
        entered: Arc<Semaphore>,
        release: Arc<Semaphore>,
    }

    impl AggregateGatedProvider {
        async fn transport(
            self: &Arc<Self>,
        ) -> (Arc<dyn EmbeddingProvider>, crate::http_stub::HttpStub) {
            let observed = self.clone();
            let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
                "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let state = observed.clone();
                    async move {
                        let local = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                        state.max_active.fetch_max(local, Ordering::SeqCst);
                        let aggregate = state.aggregate.fetch_add(1, Ordering::SeqCst) + 1;
                        state.aggregate_max.fetch_max(aggregate, Ordering::SeqCst);
                        state.entered.add_permits(1);
                        let _local_guard = ActiveGuard(&state.active);
                        let _aggregate_guard = ActiveGuard(&state.aggregate);
                        state.release.acquire().await.unwrap().forget();
                        let data = body["input"].as_array().unwrap().iter().enumerate()
                            .map(|(index, _)| serde_json::json!({"index":index,"embedding":vec![1.0_f32;768]}))
                            .collect::<Vec<_>>();
                        axum::Json(serde_json::json!({"data":data}))
                    }
                }),
            )).await;
            let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url: server.url.clone(),
                api_key: "test-key".into(),
                model: "aggregate-context-provider".into(),
                dimensions: 768,
                send_dimensions_param: false,
                query_instruction: String::new(),
                document_prefix: String::new(),
            }));
            (provider, server)
        }
    }

    struct ErrorThenSuccessProvider {
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        entered: Notify,
        release: Semaphore,
    }

    impl ErrorThenSuccessProvider {
        async fn start() -> (
            Arc<Self>,
            Arc<dyn EmbeddingProvider>,
            crate::http_stub::HttpStub,
        ) {
            use axum::response::IntoResponse;

            let state = Arc::new(Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Semaphore::new(0),
            });
            let observed = state.clone();
            let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
                "/embeddings",
                axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let state = observed.clone();
                    async move {
                        let call = state.calls.fetch_add(1, Ordering::SeqCst);
                        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                        state.max_active.fetch_max(active, Ordering::SeqCst);
                        let _guard = ActiveGuard(&state.active);
                        state.entered.notify_waiters();
                        state.release.acquire().await.unwrap().forget();
                        if call == 0 {
                            return (
                                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                                [("Retry-After", "1")],
                                "private scripted provider failure",
                            ).into_response();
                        }
                        let data = body["input"].as_array().unwrap().iter().enumerate()
                            .map(|(index, _)| serde_json::json!({"index": index, "embedding": vec![1.0_f32; 768]}))
                            .collect::<Vec<_>>();
                        axum::Json(serde_json::json!({"data": data})).into_response()
                    }
                }),
            )).await;
            let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url: server.url.clone(),
                api_key: "test-key".into(),
                model: "error-then-success-provider".into(),
                dimensions: 768,
                send_dimensions_param: false,
                query_instruction: String::new(),
                document_prefix: String::new(),
            }));
            (state, provider, server)
        }
    }

    struct MixedProvider {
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

    impl MixedProvider {
        async fn start() -> (
            Arc<Self>,
            Arc<dyn EmbeddingProvider>,
            crate::http_stub::HttpStub,
        ) {
            let state = Arc::new(Self {
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Semaphore::new(0),
                order: Mutex::new(Vec::new()),
            });
            let observed = state.clone();
            let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
                "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let state = observed.clone();
                    async move {
                        let inputs = body["input"].as_array().unwrap();
                        state.order.lock().unwrap().extend(inputs.iter().map(|input| input.as_str().unwrap().to_owned()));
                        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                        state.max_active.fetch_max(active, Ordering::SeqCst);
                        let _guard = ActiveGuard(&state.active);
                        state.entered.notify_waiters();
                        state.release.acquire().await.unwrap().forget();
                        let data = inputs.iter().enumerate().map(|(index, _)|
                            serde_json::json!({"index":index,"embedding":vec![1.0_f32;768]})).collect::<Vec<_>>();
                        axum::Json(serde_json::json!({"data":data}))
                    }
                }),
            )).await;
            let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url: server.url.clone(),
                api_key: "test-key".into(),
                model: "mixed-test-provider".into(),
                dimensions: 768,
                send_dimensions_param: false,
                query_instruction: String::new(),
                document_prefix: String::new(),
            }));
            (state, provider, server)
        }
    }

    impl GatedProvider {
        async fn start(
            permits: usize,
        ) -> (
            Arc<Self>,
            Arc<dyn EmbeddingProvider>,
            crate::http_stub::HttpStub,
        ) {
            let state = Arc::new(Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                entered: Notify::new(),
                release: Semaphore::new(permits),
                width: 768,
            });
            let observed = state.clone();
            let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
                "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                    let state = observed.clone();
                    async move {
                        state.calls.fetch_add(1, Ordering::SeqCst);
                        let active = state.active.fetch_add(1, Ordering::SeqCst) + 1;
                        state.max_active.fetch_max(active, Ordering::SeqCst);
                        let _guard = ActiveGuard(&state.active);
                        state.entered.notify_waiters();
                        state.release.acquire().await.unwrap().forget();
                        let data = body["input"].as_array().unwrap().iter().enumerate()
                            .map(|(index, _)| serde_json::json!({"index":index,"embedding":vec![1.0_f32;state.width]}))
                            .collect::<Vec<_>>();
                        axum::Json(serde_json::json!({"data":data}))
                    }
                }),
            )).await;
            let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
                base_url: server.url.clone(),
                api_key: "test-key".into(),
                model: "gated-test-provider".into(),
                dimensions: 768,
                send_dimensions_param: false,
                query_instruction: String::new(),
                document_prefix: String::new(),
            }));
            (state, provider, server)
        }
    }

    async fn vector_provider(
        width: usize,
        gated: bool,
    ) -> (
        Arc<dyn EmbeddingProvider>,
        crate::http_stub::HttpStub,
        Arc<Notify>,
        Arc<Semaphore>,
    ) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Semaphore::new(usize::from(!gated)));
        let observed = entered.clone();
        let gate = release.clone();
        let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let entered = observed.clone();
                let release = gate.clone();
                async move {
                    entered.notify_one();
                    let _permit = release.acquire().await.unwrap();
                    let data = body["input"].as_array().unwrap().iter().enumerate().map(|(index, _)|
                        serde_json::json!({"index":index,"embedding":vec![1.0_f32;width]})).collect::<Vec<_>>();
                    axum::Json(serde_json::json!({"data":data}))
                }
            }),
        )).await;
        let provider = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: server.url.clone(),
            api_key: "test-key".into(),
            model: "snapshot-http-provider".into(),
            dimensions: width,
            send_dimensions_param: false,
            query_instruction: String::new(),
            document_prefix: String::new(),
        }));
        (provider, server, entered, release)
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn seed(request: &loco_rs::TestServer, ctx: &AppContext) -> (Uuid, Uuid) {
        let crate::requests::fixtures::TestTenant {
            tenant_id,
            workspace_id,
            ..
        } = crate::requests::fixtures::TestTenant::create(
            request,
            ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        seed_embeddable_entity(ctx, tenant_id, workspace_id).await
    }

    async fn seed_embeddable_entity(
        ctx: &AppContext,
        tenant_id: Uuid,
        workspace_id: Uuid,
    ) -> (Uuid, Uuid) {
        let definition = serde_json::from_value(serde_json::json!({
            "name": "note",
            "entity_types": { "note": { "fields": {
                "title": { "type": "string", "required": true, "x-embed": true }
            } } }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            tenant_id,
            workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");
        let entity = entity_entities::create(
            &ctx.db,
            workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: serde_json::json!({ "title": "original" }),
            },
            None,
        )
        .await
        .expect("create entity");
        (workspace_id, entity.id)
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn seed_without_embeddable_content(
        request: &loco_rs::TestServer,
        ctx: &AppContext,
    ) -> (Uuid, Uuid) {
        let crate::requests::fixtures::TestTenant {
            tenant_id,
            workspace_id,
            ..
        } = crate::requests::fixtures::TestTenant::create(
            request,
            ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        seed_plain_entity(ctx, tenant_id, workspace_id).await
    }

    async fn seed_plain_entity(
        ctx: &AppContext,
        tenant_id: Uuid,
        workspace_id: Uuid,
    ) -> (Uuid, Uuid) {
        let definition = serde_json::from_value(serde_json::json!({
            "name": "plain",
            "entity_types": { "plain": { "fields": {
                "title": { "type": "string", "required": true }
            } } }
        }))
        .expect("parse definition");
        schema_schemas::create_schema(
            &ctx.db,
            tenant_id,
            workspace_id,
            definition,
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .expect("create schema");
        let entity = entity_entities::create(
            &ctx.db,
            workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "plain".into(),
                data: serde_json::json!({ "title": "not embedded" }),
            },
            None,
        )
        .await
        .expect("create entity");
        (workspace_id, entity.id)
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
        use std::time::Duration;
        use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;
        use yorishiro::models::queue_job_lifecycles::{Admission, lease_duration};

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, _server, entered, release) = vector_provider(768, true).await;
            ctx.shared_store.insert(provider);
            let args = EmbeddingSyncArgs {
                lifecycle_id: None,
                workspace_id,
                entity_id,
                worker_class: WorkerClass::Shared,
            };
            yorishiro::workers::embedding_sync::enqueue_for_class(&ctx, args)
                .await
                .unwrap();
            let delivery = outbox::Entity::find()
                .filter(outbox::Column::WorkspaceId.eq(workspace_id))
                .all(&ctx.db)
                .await
                .unwrap()
                .into_iter()
                .find(|row| row.payload["entity_id"] == entity_id.to_string())
                .unwrap();
            let id = delivery.id;
            let args: EmbeddingSyncArgs = serde_json::from_value(delivery.payload).unwrap();
            let worker = EmbeddingSyncWorker::build(&ctx);
            let check_lease = async {
                tokio::time::timeout(Duration::from_secs(5), entered.notified())
                    .await
                    .unwrap();
                let initial_expiry = wait_until(
                    "document worker renews its lease",
                    Duration::from_secs(5),
                    || async {
                        let row = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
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
            let completed = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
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
        use std::time::Duration;
        use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;
        use yorishiro::models::queue_job_lifecycles::Admission;

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (gate, provider, _server) = ErrorThenSuccessProvider::start().await;
            ctx.shared_store.insert(provider);
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .unwrap();
            let delivery = outbox::Entity::find()
                .filter(outbox::Column::WorkspaceId.eq(workspace_id))
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
            let id = delivery.id;
            let args = serde_json::from_value(delivery.payload).unwrap();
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
            let row = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
            assert_eq!(row.attempt, 2);
            assert_eq!(row.status, LifecycleStatus::Running.as_db_str());
            let entity = entity_entities::Entity::find_by_id(entity_id)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(entity.embedding_result_failed, None);
        })
        .await;
    }

    #[tokio::test]
    async fn failed_admission_closes_the_lifecycle() {
        use sea_orm::ConnectionTrait;
        use yorishiro::models::_entities::queue_job_dispatch_outbox as outbox;

        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .unwrap();
            let delivery = outbox::Entity::find()
                .filter(outbox::Column::WorkspaceId.eq(workspace_id))
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap();
            let id = delivery.id;
            let args: EmbeddingSyncArgs = serde_json::from_value(delivery.payload).unwrap();
            // Direct write (c): the trigger fails the admission update but leaves the close possible.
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

            let row = Entity::find_by_id(id).one(&ctx.db).await.unwrap().unwrap();
            assert_eq!(row.status, LifecycleStatus::Failed.as_db_str());
            assert_eq!(row.attempt, 0);
            assert!(row.admitted_at.is_none());
            assert!(row.error.unwrap().contains("test admission failure"));
            let trail = api_events::Entity::find()
                .filter(api_events::Column::JobId.eq(id))
                .filter(api_events::Column::Outcome.eq("failed"))
                .one(&ctx.db)
                .await
                .unwrap()
                .expect("the failed delivery is in the trail");
            assert_eq!(
                trail.error_message.as_deref(),
                Some("the queue delivery failed before admission")
            );
            assert!(
                trail.resources.to_string().contains(&entity_id.to_string()),
                "the admission failure names the entity: {}",
                trail.resources
            );
        })
        .await;
    }

    #[tokio::test]
    async fn provider_failures_are_terminal_and_do_not_requeue() {
        use loco_rs::{app::Hooks, bgworker::JobStatus};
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
                let mut worker_ctx = ctx.clone();
                let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
                yorishiro::workers::embedding_sync::enqueue_for_class(
                    &ctx,
                    EmbeddingSyncArgs {
                        lifecycle_id: None,
                        workspace_id,
                        entity_id,
                        worker_class: WorkerClass::Shared,
                    },
                ).await.unwrap();
                let running = queue.clone();
                let worker = tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
                let directory = tempfile::tempdir().unwrap();
                let queue_ref = &queue;
                let dir = directory.path();
                let outcome = std::panic::AssertUnwindSafe(tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let lifecycle_id = wait_until("provider failure to be recorded", std::time::Duration::from_secs(10), || async move {
                        let dump = queue_ref.dump(dir, None, None).await.unwrap();
                        let jobs: Vec<bgworker::Job> = serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                        let owned: Vec<_> = jobs.iter().filter(|job| job.data["entity_id"] == entity_id.to_string()
                            && job.data["workspace_id"] == workspace_id.to_string()).collect();
                        if owned.iter().any(|job| job.status == JobStatus::Failed) {
                            assert_eq!(owned.len(), 1, "provider failure must not requeue");
                            Some(serde_json::from_value::<Uuid>(owned[0].data["lifecycle_id"].clone()).unwrap())
                        } else {
                            None
                        }
                    }).await;
                    let lifecycle = Entity::find_by_id(lifecycle_id).one(&ctx.db).await.unwrap().unwrap();
                    assert_eq!(lifecycle.status, LifecycleStatus::Failed.as_db_str());
                    assert!(lifecycle.error.is_some());
                    let entity = entity_entities::Entity::find_by_id(entity_id).one(&ctx.db).await.unwrap().unwrap();
                    assert_eq!(entity.embedding_result_failed, Some(true));
                    assert_eq!(entity.embedding_result_error.as_deref(), Some(kind.expected_reason()));
                    assert!(entity.embedding_result_failed_at.is_some());
                    assert_eq!(entity.embedding_result_token.as_deref(), Some(entity.embedding_sync_token.as_str()));
                    let outbox = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(lifecycle_id).one(&ctx.db).await.unwrap().unwrap();
                    assert!(outbox.published_at.is_some());
                    let trail = api_events::Entity::find()
                        .filter(api_events::Column::JobId.eq(lifecycle_id))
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
                            Some("the embedding provider's output does not fit this workspace's configured model or dimensions")
                        );
                    }
                })).catch_unwind().await;
                App::on_shutdown(&worker_ctx).await;
                queue.shutdown().unwrap();
                let drained = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
                queue.close().await.unwrap();
                match outcome {
                    Ok(result) => result.expect("configured queue records provider failure"),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
                drained.unwrap().unwrap().unwrap();
            }).await;
        }
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "three live worker entry points must contend for the same installed provider limiter before teardown"
    )]
    async fn three_document_worker_entries_share_the_installed_limiter() {
        boot_request_with::<App, _, _>(&[("queue.num_workers", 3.into())], |request, ctx| async move {
            let (workspace_id, first) = seed(&request, &ctx).await;
            let second = entity_entities::create(
                &ctx.db,
                workspace_id,
                entity_entities::CreateEntityInput {
                    provenance: None,
                    entity_type: "note".into(),
                    data: serde_json::json!({"title":"second"}),
                },
                None,
            )
            .await
            .unwrap()
            .id;
            let third = entity_entities::create(
                &ctx.db,
                workspace_id,
                entity_entities::CreateEntityInput {
                    provenance: None,
                    entity_type: "note".into(),
                    data: serde_json::json!({"title":"third"}),
                },
                None,
            )
            .await
            .unwrap()
            .id;
            let (provider, transport, _server) = GatedProvider::start(0).await;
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
                std::time::Duration::from_secs(10),
                || async move { (calls.load(Ordering::SeqCst) != 0).then_some(()) },
            )
            .await;
            let observation = &harness.observation;
            let queue_ids_ref = &queue_ids;
            let processing = try_wait_until(std::time::Duration::from_secs(5), || async move {
                let count = observation
                    .owned_count(queue_ids_ref, Some(vec![bgworker::JobStatus::Processing]))
                    .await;
                (count == 3).then_some(count)
            })
            .await;
            let Some(processing) = processing else {
                panic!(
                    "expected all 3 owned jobs processing: timed out; jobs={:?}, provider calls={}, active={}, max_active={}",
                    harness.observation.owned_statuses(&queue_ids).await,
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
            assert_eq!(harness.observation.owned_count(&queue_ids, None).await, 3);
            provider.release.add_permits(3);
            let lifecycle_ids_ref = &lifecycle_ids;
            let db = &ctx.db;
            wait_until(
                "all queued jobs to complete",
                std::time::Duration::from_secs(10),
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
            harness.shutdown().await;
        })
        .await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "controlled document and query deliveries share one limiter and verify admission order before draining workers"
    )]
    async fn document_and_query_workers_share_fifo_embedding_admission() {
        use loco_rs::{app::Hooks, bgworker::JobStatus};
        boot_request_with::<App, _, _>(&[("queue.num_workers", 2.into())], |request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, transport, _server) = MixedProvider::start().await;
            ctx.shared_store.insert(transport);
            let mut worker_ctx = ctx.clone();
            let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let queue_ref = &queue;
            let dir = directory.path();
            let outcome = std::panic::AssertUnwindSafe(async {
                wait_until(
                    "production relay to publish the document",
                    std::time::Duration::from_secs(10),
                    || async move {
                        let dump = queue_ref.dump(dir, None, None).await.unwrap();
                        let jobs: Vec<bgworker::Job> =
                            serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                        jobs.iter()
                            .any(|job| job.data["entity_id"] == entity_id.to_string())
                            .then_some(())
                    },
                )
                .await;
            })
            .catch_unwind()
            .await;
            if let Err(panic) = outcome {
                App::on_shutdown(&worker_ctx).await;
                queue.close().await.unwrap();
                std::panic::resume_unwind(panic);
            }
            let running = queue.clone();
            let worker =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            let outcome = std::panic::AssertUnwindSafe(async {
                let active = &provider.active;
                wait_until(
                    "document to acquire the provider first",
                    std::time::Duration::from_secs(1),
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
                let query_ref = &query;
                let request_id = try_wait_until(std::time::Duration::from_secs(10), || async move {
                    if query_ref.is_finished() {
                        return Some(None);
                    }
                    let dump = queue_ref.dump(dir, None, None).await.unwrap();
                    let jobs: Vec<bgworker::Job> =
                        serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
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
                        let dump = queue.dump(directory.path(), None, None).await.unwrap();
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
                    std::time::Duration::from_secs(1),
                    || async move { (order.lock().unwrap().len() >= 2).then_some(()) },
                )
                .await;
                let inputs = provider.order.lock().unwrap().clone();
                assert_eq!(inputs.len(), 2);
                assert!(inputs[0].contains("original"));
                assert_eq!(inputs[1], "alpha");
                provider.release.add_permits(1);
                let db = &ctx.db;
                wait_until(
                    "both actual queue deliveries to complete",
                    std::time::Duration::from_secs(10),
                    || async move {
                        let dump = queue_ref.dump(dir, None, None).await.unwrap();
                        let jobs: Vec<bgworker::Job> =
                            serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                        let document = jobs.iter().find(|job| {
                            job.data["entity_id"] == entity_id.to_string()
                                && job.status == JobStatus::Completed
                        });
                        let query = jobs.iter().any(|job| {
                            job.data["request_id"] == request_id.to_string()
                                && job.status == JobStatus::Completed
                        });
                        let document = document.filter(|_| query)?;
                        let lifecycle_id =
                            Uuid::parse_str(document.data["lifecycle_id"].as_str().unwrap())
                                .unwrap();
                        let lifecycle = Entity::find_by_id(lifecycle_id)
                            .one(db)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(lifecycle.status, LifecycleStatus::Completed.as_db_str());
                        Some(())
                    },
                )
                .await;
                assert_eq!(query.await.unwrap().unwrap().vector.len(), 768);
                assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
            })
            .catch_unwind()
            .await;
            provider.release.add_permits(2);
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            if let Err(panic) = outcome {
                std::panic::resume_unwind(panic);
            }
            drained.unwrap().unwrap().unwrap();
        })
        .await;
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "one running worker observes a provider error and then proves the original limiter admits the next delivery"
    )]
    async fn provider_error_releases_real_worker_permit_without_replacement() {
        use loco_rs::{app::Hooks, bgworker::JobStatus};
        boot_request_with::<App, _, _>(
            &[("queue.num_workers", 2.into())],
            |request, ctx| async move {
                let (workspace_id, entity_id) = seed(&request, &ctx).await;
                let (provider, transport, _server) = ErrorThenSuccessProvider::start().await;
                ctx.shared_store.insert(transport);
                let mut worker_ctx = ctx.clone();
                let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
                yorishiro::workers::embedding_sync::enqueue_for_class(
                    &ctx,
                    EmbeddingSyncArgs {
                        lifecycle_id: None,
                        workspace_id,
                        entity_id,
                        worker_class: WorkerClass::Shared,
                    },
                )
                .await
                .unwrap();
                let directory = tempfile::tempdir().unwrap();
                let queue_ref = &queue;
                let dir = directory.path();
                let published = try_wait_until(std::time::Duration::from_secs(10), || async move {
                    let dump = queue_ref.dump(dir, None, None).await.unwrap();
                    let jobs: Vec<bgworker::Job> =
                        serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                    let job = jobs.iter().find(|job| {
                        job.data["entity_id"] == entity_id.to_string()
                            && job.data["workspace_id"] == workspace_id.to_string()
                    })?;
                    Some(serde_json::from_value::<Uuid>(job.data["lifecycle_id"].clone()).unwrap())
                })
                .await;
                let Some(failed_id) = published else {
                    App::on_shutdown(&worker_ctx).await;
                    queue.close().await.unwrap();
                    panic!("production relay did not publish the first delivery");
                };
                let running = queue.clone();
                let worker =
                    tokio::spawn(
                        async move { running.run(vec![WorkerTarget::Shared.tag()]).await },
                    );
                let outcome = std::panic::AssertUnwindSafe(tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    async {
                        let active = &provider.active;
                        wait_until(
                            "first delivery to acquire the embedding permit",
                            std::time::Duration::from_secs(1),
                            || async move { (active.load(Ordering::SeqCst) == 1).then_some(()) },
                        )
                        .await;
                        yorishiro::workers::embedding_sync::enqueue_for_class(
                            &ctx,
                            EmbeddingSyncArgs {
                                lifecycle_id: None,
                                workspace_id,
                                entity_id,
                                worker_class: WorkerClass::Shared,
                            },
                        )
                        .await
                        .unwrap();
                        let waiting_id = wait_until(
                            "the second delivery to be published",
                            std::time::Duration::from_secs(10),
                            || async move {
                                let dump = queue_ref.dump(dir, None, None).await.unwrap();
                                let jobs: Vec<bgworker::Job> =
                                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                        .unwrap();
                                let job = jobs.iter().find(|job| {
                                    job.data["entity_id"] == entity_id.to_string()
                                        && job.data["workspace_id"] == workspace_id.to_string()
                                        && job.data["lifecycle_id"] != failed_id.to_string()
                                })?;
                                Some(
                                    serde_json::from_value::<Uuid>(
                                        job.data["lifecycle_id"].clone(),
                                    )
                                    .unwrap(),
                                )
                            },
                        )
                        .await;
                        wait_until(
                            "both deliveries to be processing behind one provider permit",
                            std::time::Duration::from_secs(10),
                            || async move {
                                let dump = queue_ref.dump(dir, None, None).await.unwrap();
                                let jobs: Vec<bgworker::Job> =
                                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                        .unwrap();
                                let processing = jobs
                                    .iter()
                                    .filter(|job| {
                                        [failed_id.to_string(), waiting_id.to_string()].contains(
                                            &job.data["lifecycle_id"]
                                                .as_str()
                                                .unwrap_or_default()
                                                .to_owned(),
                                        ) && job.status == JobStatus::Processing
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
                            std::time::Duration::from_secs(10),
                            || async move {
                                let row = Entity::find_by_id(failed_id)
                                    .one(&app.db)
                                    .await
                                    .unwrap()
                                    .unwrap();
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
                        wait_until(
                            "the failed and waiting deliveries to reach their final states",
                            std::time::Duration::from_secs(10),
                            || async move {
                                let dump = queue_ref.dump(dir, None, None).await.unwrap();
                                let jobs: Vec<bgworker::Job> =
                                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                        .unwrap();
                                let failed = jobs.iter().any(|job| {
                                    job.data["lifecycle_id"] == failed_id.to_string()
                                        && job.status == JobStatus::Failed
                                });
                                let completed = jobs.iter().any(|job| {
                                    job.data["lifecycle_id"] == waiting_id.to_string()
                                        && job.status == JobStatus::Completed
                                });
                                (failed && completed).then_some(())
                            },
                        )
                        .await;
                        let row = Entity::find_by_id(waiting_id)
                            .one(&ctx.db)
                            .await
                            .unwrap()
                            .unwrap();
                        assert_eq!(row.status, LifecycleStatus::Completed.as_db_str());
                        assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
                        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
                    },
                ))
                .catch_unwind()
                .await;
                provider.release.add_permits(2);
                App::on_shutdown(&worker_ctx).await;
                queue.shutdown().unwrap();
                let drained =
                    tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
                queue.close().await.unwrap();
                match outcome {
                    Ok(result) => {
                        result.expect(
                            "failed delivery releases the permit to the next actual worker",
                        );
                    }
                    Err(panic) => std::panic::resume_unwind(panic),
                }
                drained.unwrap().unwrap().unwrap();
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
        provider: Arc<GatedProvider>,
    ) {
        let (workspace_id, first) = seed(request, &harness.ctx).await;
        let second = entity_entities::create(
            &harness.ctx.db,
            workspace_id,
            entity_entities::CreateEntityInput {
                provenance: None,
                entity_type: "note".into(),
                data: serde_json::json!({"title":"second"}),
            },
            None,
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
            std::time::Duration::from_secs(5),
            || async move { (active.load(Ordering::SeqCst) == 1).then_some(()) },
        )
        .await;
        let observation = &harness.observation;
        let queue_ids_ref = &queue_ids;
        wait_until(
            "both owned deliveries to be processing",
            std::time::Duration::from_secs(5),
            || async move {
                (observation
                    .owned_count(queue_ids_ref, Some(vec![bgworker::JobStatus::Processing]))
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
        assert_eq!(harness.observation.owned_count(&queue_ids, None).await, 2);
        provider.release.add_permits(2);
        let ids_ref = &ids;
        let db = &harness.ctx.db;
        let completed = try_wait_until(std::time::Duration::from_secs(10), || async move {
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
        assert_eq!(harness.observation.owned_count(&queue_ids, None).await, 2);
        assert_eq!(final_rows.iter().filter(|r| ids.contains(&r.id)).count(), 2);
    }

    #[expect(
        clippy::future_not_send,
        reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
    )]
    async fn run_backend_admission_scenario(
        request: &loco_rs::TestServer,
        harness: QueueHarness,
        provider: Arc<GatedProvider>,
    ) {
        let result = std::panic::AssertUnwindSafe(run_backend_admission_scenario_inner(
            request, &harness, provider,
        ))
        .catch_unwind()
        .await;
        harness.shutdown().await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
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
        let aggregate = Arc::new(AtomicUsize::new(0));
        let aggregate_max = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let provider_a = Arc::new(AggregateGatedProvider {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            aggregate: aggregate.clone(),
            aggregate_max: aggregate_max.clone(),
            entered: entered.clone(),
            release: release.clone(),
        });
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
                let result = std::panic::AssertUnwindSafe(async {
                    let (id_a, _) = harness_a.enqueue(workspace, entity).await;
                    let entered_ref = &entered;
                    wait_until(
                        "the provider to be entered",
                        std::time::Duration::from_secs(3),
                        || async move { (entered_ref.available_permits() != 0).then_some(()) },
                    )
                    .await;
                    tokio::time::timeout(std::time::Duration::from_secs(3), entered.acquire())
                        .await
                        .unwrap()
                        .unwrap()
                        .forget();
                    let provider_b = Arc::new(AggregateGatedProvider {
                        active: AtomicUsize::new(0),
                        max_active: AtomicUsize::new(0),
                        aggregate: aggregate.clone(),
                        aggregate_max: aggregate_max.clone(),
                        entered: entered.clone(),
                        release: release.clone(),
                    });
                    boot_request_with::<App, _, _>(
                        &[("queue.num_workers", 2.into())],
                        |request_b, ctx_b| async move {
                            let (workspace_b, entity_b) = seed(&request_b, &ctx_b).await;
                            let (transport, _server_b) = provider_b.transport().await;
                            ctx_b.shared_store.insert(transport.clone());
                            let harness_b = QueueHarness::lane(ctx_b).await;
                            let cleanup_release_b = release.clone();
                            let result_b = std::panic::AssertUnwindSafe(async {
                                let (id_b, _) = harness_b.enqueue(workspace_b, entity_b).await;
                                let aggregate_ref = &aggregate;
                                wait_until(
                                    "both contexts to hold a provider call",
                                    std::time::Duration::from_secs(3),
                                    || async move {
                                        (aggregate_ref.load(Ordering::SeqCst) >= 2).then_some(())
                                    },
                                )
                                .await;
                                release.add_permits(2);
                                let db_b = &harness_b.ctx.db;
                                wait_until(
                                    "the second context's lifecycle to complete",
                                    std::time::Duration::from_secs(5),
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
                                assert_eq!(provider_b.max_active.load(Ordering::SeqCst), 1);
                            })
                            .catch_unwind()
                            .await;
                            cleanup_release_b.add_permits(2);
                            harness_b.shutdown().await;
                            if let Err(panic) = result_b {
                                std::panic::resume_unwind(panic);
                            }
                        },
                    )
                    .await;
                    let db_a = &harness_a.ctx.db;
                    wait_until(
                        "the first context's lifecycle to complete",
                        std::time::Duration::from_secs(5),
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
                    assert_eq!(provider_a.max_active.load(Ordering::SeqCst), 1);
                    assert_eq!(aggregate_max.load(Ordering::SeqCst), 2);
                })
                .catch_unwind()
                .await;
                cleanup_release_a.add_permits(2);
                harness_a.shutdown().await;
                if let Err(panic) = result {
                    std::panic::resume_unwind(panic);
                }
            },
        )
        .await;
    }

    #[tokio::test]
    async fn configured_queue_deliveries_wait_for_embedding_capacity() {
        boot_request_with::<App, _, _>(
            &[("queue.num_workers", 2.into())],
            |request, ctx| async move {
                let (provider, transport, _server) = GatedProvider::start(0).await;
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
                use loco_rs::{app::Hooks, bgworker::JobStatus};
                let (workspace_id, entity_id) = if disabled {
                    seed(&request, &ctx).await
                } else {
                    seed_without_embeddable_content(&request, &ctx).await
                };
                let (provider, _server, _, _) = vector_provider(768, false).await;
                ctx.shared_store.insert(if disabled {
                    disabled_provider(&ctx).await
                } else {
                    provider
                });
                let mut worker_ctx = ctx.clone();
                let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
                yorishiro::workers::embedding_sync::enqueue_for_class(
                    &ctx,
                    EmbeddingSyncArgs {
                        lifecycle_id: None,
                        workspace_id,
                        entity_id,
                        worker_class: WorkerClass::Shared,
                    },
                )
                .await
                .unwrap();
                let running = queue.clone();
                let worker =
                    tokio::spawn(
                        async move { running.run(vec![WorkerTarget::Shared.tag()]).await },
                    );
                let directory = tempfile::tempdir().unwrap();
                let queue_ref = &queue;
                let dir = directory.path();
                let db = &ctx.db;
                let outcome = std::panic::AssertUnwindSafe(async {
                    wait_until(
                        "configured queue to complete the no-op",
                        std::time::Duration::from_secs(10),
                        || async move {
                            let dump = queue_ref.dump(dir, None, None).await.unwrap();
                            let jobs: Vec<bgworker::Job> =
                                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                    .unwrap();
                            let job = jobs.iter().find(|job| {
                                job.data["entity_id"] == entity_id.to_string()
                                    && job.status == JobStatus::Completed
                            })?;
                            let id = Uuid::parse_str(job.data["lifecycle_id"].as_str().unwrap())
                                .unwrap();
                            let lifecycle = Entity::find_by_id(id).one(db).await.unwrap().unwrap();
                            assert_eq!(lifecycle.status, LifecycleStatus::Completed.as_db_str());
                            assert_eq!(
                                lifecycle.error.as_deref(),
                                Some(if disabled {
                                    "embedding provider explicitly disabled"
                                } else {
                                    "entity has no x-embed content"
                                })
                            );
                            Some(())
                        },
                    )
                    .await;
                })
                .catch_unwind()
                .await;
                App::on_shutdown(&worker_ctx).await;
                queue.shutdown().unwrap();
                let drained =
                    tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
                queue.close().await.unwrap();
                match outcome {
                    Ok(()) => {}
                    Err(panic) => std::panic::resume_unwind(panic),
                }
                drained.unwrap().unwrap().unwrap();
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
        use loco_rs::{app::Hooks, bgworker::JobStatus};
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
            let mut worker_ctx = ctx.clone();
            let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .unwrap();
            let running = queue.clone();
            let worker =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            let directory = tempfile::tempdir().unwrap();
            let queue_ref = &queue;
            let dir = directory.path();
            let app = &ctx;
            let outcome = std::panic::AssertUnwindSafe(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                async {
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
                    let stale_id = wait_until(
                        "the stale delivery to be cancelled",
                        std::time::Duration::from_secs(10),
                        || async move {
                            let dump = queue_ref.dump(dir, None, None).await.unwrap();
                            let jobs: Vec<bgworker::Job> =
                                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                    .unwrap();
                            let job = jobs.iter().find(|job| {
                                job.data["entity_id"] == entity_id.to_string()
                                    && job.status == JobStatus::Completed
                            })?;
                            let id = Uuid::parse_str(job.data["lifecycle_id"].as_str().unwrap())
                                .unwrap();
                            let lifecycle =
                                Entity::find_by_id(id).one(&app.db).await.unwrap().unwrap();
                            assert_eq!(lifecycle.status, LifecycleStatus::Cancelled.as_db_str());
                            assert_eq!(
                                vector_rows(app, entity_id).await,
                                0,
                                "the stale vector must not be stored"
                            );
                            Some(id)
                        },
                    )
                    .await;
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
                    wait_until(
                        "the REST update's delivery to complete",
                        std::time::Duration::from_secs(10),
                        || async move {
                            let dump = queue_ref.dump(dir, None, None).await.unwrap();
                            let jobs: Vec<bgworker::Job> =
                                serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                    .unwrap();
                            let job = jobs.iter().find(|job| {
                                job.data["entity_id"] == entity_id.to_string()
                                    && job.data["lifecycle_id"] != stale_id.to_string()
                                    && job.status == JobStatus::Completed
                            })?;
                            let id = Uuid::parse_str(job.data["lifecycle_id"].as_str().unwrap())
                                .unwrap();
                            let lifecycle =
                                Entity::find_by_id(id).one(&app.db).await.unwrap().unwrap();
                            assert_eq!(lifecycle.status, LifecycleStatus::Completed.as_db_str());
                            assert_eq!(vector_rows(app, entity_id).await, 1);
                            Some(())
                        },
                    )
                    .await;
                },
            ))
            .catch_unwind()
            .await;
            release.add_permits(2);
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            match outcome {
                Ok(result) => result
                    .expect("configured queue supersedes stale data and completes the REST update"),
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
        })
        .await;
    }

    /// An entity deleted while it is being embedded is the one zero-row outcome that is not a conflict: there is nothing left to embed.
    #[tokio::test]
    async fn an_entity_deleted_during_embedding_is_skipped_without_a_vector() {
        use loco_rs::{app::Hooks, bgworker::JobStatus};
        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (provider, _server, entered, release) = vector_provider(768, true).await;
            ctx.shared_store.insert(provider);

            let mut worker_ctx = ctx.clone();
            let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
            yorishiro::workers::embedding_sync::enqueue_for_class(
                &ctx,
                EmbeddingSyncArgs {
                    lifecycle_id: None,
                    workspace_id,
                    entity_id,
                    worker_class: WorkerClass::Shared,
                },
            )
            .await
            .unwrap();
            let running = queue.clone();
            let worker =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            let directory = tempfile::tempdir().unwrap();
            let queue_ref = &queue;
            let dir = directory.path();
            let app = &ctx;
            let outcome = std::panic::AssertUnwindSafe(tokio::time::timeout(
                std::time::Duration::from_secs(10),
                async {
                    tokio::join!(
                        wait_until(
                            "the deleted entity's delivery to complete",
                            std::time::Duration::from_secs(10),
                            || async move {
                                let dump = queue_ref.dump(dir, None, None).await.unwrap();
                                let jobs: Vec<bgworker::Job> =
                                    serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap())
                                        .unwrap();
                                let job = jobs.iter().find(|job| {
                                    job.data["entity_id"] == entity_id.to_string()
                                        && job.status == JobStatus::Completed
                                })?;
                                let id =
                                    Uuid::parse_str(job.data["lifecycle_id"].as_str().unwrap())
                                        .unwrap();
                                let lifecycle =
                                    Entity::find_by_id(id).one(&app.db).await.unwrap().unwrap();
                                assert_eq!(
                                    lifecycle.status,
                                    LifecycleStatus::Completed.as_db_str()
                                );
                                assert_eq!(vector_rows(app, entity_id).await, 0);
                                Some(())
                            },
                        ),
                        async {
                            entered.notified().await;
                            entity_entities::delete(&ctx.db, workspace_id, entity_id)
                                .await
                                .unwrap();
                            release.add_permits(1);
                        }
                    )
                },
            ))
            .catch_unwind()
            .await;
            release.add_permits(1);
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            match outcome {
                Ok(result) => {
                    result.expect("configured queue skips the deleted entity");
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
        })
        .await;
    }

    /// Structural failures are recorded as terminal lifecycle failures rather than completed jobs.
    #[tokio::test]
    async fn a_live_dimension_failure_is_not_marked_completed() {
        use loco_rs::{app::Hooks, bgworker::JobStatus};
        boot_request::<App, _, _>(|request, ctx| async move {
            let (workspace_id, entity_id) = seed(&request, &ctx).await;
            let (original_provider, _original_server, _, _) = vector_provider(768, false).await;
            let (provider, _server, _, _) = vector_provider(1024, false).await;
            ctx.shared_store.insert(original_provider.clone());

            let mut worker_ctx = ctx.clone();
            let queue = crate::requests::jobs::shared_target_queue(&mut worker_ctx).await;
            let running = queue.clone();
            let worker =
                tokio::spawn(async move { running.run(vec![WorkerTarget::Shared.tag()]).await });
            let job = || EmbeddingSyncArgs {
                lifecycle_id: None,
                workspace_id,
                entity_id,
                worker_class: WorkerClass::Shared,
            };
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
            let directory = tempfile::tempdir().unwrap();
            let queue_ref = &queue;
            let dir = directory.path();
            let db = &ctx.db;
            let outcome = std::panic::AssertUnwindSafe(async {
                let lifecycle = wait_until(
                    "configured queue to record the dimension failure",
                    std::time::Duration::from_secs(10),
                    || async move {
                        let dump = queue_ref.dump(dir, None, None).await.unwrap();
                        let jobs: Vec<bgworker::Job> =
                            serde_yaml::from_str(&std::fs::read_to_string(dump).unwrap()).unwrap();
                        let job = jobs.iter().find(|job| {
                            job.data["entity_id"] == entity_id.to_string()
                                && job.status == JobStatus::Failed
                        })?;
                        let id =
                            Uuid::parse_str(job.data["lifecycle_id"].as_str().unwrap()).unwrap();
                        let lifecycle = Entity::find_by_id(id).one(db).await.unwrap().unwrap();
                        (lifecycle.status == LifecycleStatus::Failed.as_db_str()
                            && lifecycle.error.is_some())
                        .then_some(lifecycle)
                    },
                )
                .await;
                assert_eq!(lifecycle.status, LifecycleStatus::Failed.as_db_str());
                assert!(lifecycle.error.is_some());
            })
            .catch_unwind()
            .await;
            App::on_shutdown(&worker_ctx).await;
            queue.shutdown().unwrap();
            let drained = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
            queue.close().await.unwrap();
            match outcome {
                Ok(()) => {}
                Err(panic) => std::panic::resume_unwind(panic),
            }
            drained.unwrap().unwrap().unwrap();
        })
        .await;
    }
}
