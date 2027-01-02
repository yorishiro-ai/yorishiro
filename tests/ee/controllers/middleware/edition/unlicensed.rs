//! An enterprise build without an active licence: no enterprise route, document entry, task, stored setting or configuration applies.

use std::sync::Arc;

use futures::FutureExt;

use loco_rs::app::{AppContext, Hooks};
use loco_rs::{TestServer, task::Vars};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, EntityTrait, IntoActiveModel, PaginatorTrait, QueryFilter,
};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};
use yorishiro::models::_entities::{compute_chunks, template_versions, workspace_workspaces};
use yorishiro::models::queue_job_lifecycles;
use yorishiro::services::embedding::EmbeddingProvider;
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::queue::{QueuePolicy, concurrency_for};
use yorishiro::workers::target::WorkerTarget;

use crate::requests::fixtures::{TenantArgs, TestTenant, install_licence};
use crate::requests::{boot_request_with, jobs::finish_job, unlicensed};

/// Replaces the licence with one that lapsed a second ago, as the clock would leave it.
fn expire(ctx: &AppContext) {
    ctx.shared_store
        .insert(Arc::new(LicenceState::licensed(LicenceClaims {
            sub: "test".into(),
            plan: "pro".into(),
            exp: chrono::Utc::now().timestamp() - 1,
        })));
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn assert_enterprise_surface(request: &TestServer, served: bool) {
    let id = Uuid::now_v7();
    for (method, path) in [
        ("get", "/api/workspace/embedding-provider".to_owned()),
        ("get", "/api/workspace/entity-columns".to_owned()),
        ("delete", "/api/workspace/entity-columns/note".to_owned()),
        ("get", "/api/workspace/worker-class".to_owned()),
        ("delete", "/api/workspace/worker-class".to_owned()),
        ("get", "/api/schema-forks".to_owned()),
        ("get", format!("/api/schema-forks/{id}")),
        ("get", "/api/schemas/upstream-changes".to_owned()),
        ("get", format!("/api/schemas/{id}/versions/1/merge-preview")),
        ("post", format!("/api/schemas/{id}/versions/1/merge")),
        ("get", format!("/api/compute/nodes/{id}")),
        ("post", "/api/compute/nodes".to_owned()),
        ("post", "/api/compute/chunks/next".to_owned()),
    ] {
        let response = match method {
            "get" => request.get(&path).await,
            "post" => request.post(&path).await,
            _ => request.delete(&path).await,
        };
        // Served routes get as far as authentication.
        assert_eq!(
            response.status_code(),
            if served { 401 } else { 404 },
            "{method} {path}"
        );
    }
    // Removal is served without a licence, so a stored API key can always be taken back.
    assert_eq!(
        request
            .delete("/api/workspace/embedding-provider")
            .await
            .status_code(),
        401
    );

    let response = request.get("/docs/openapi.json").await;
    assert_eq!(response.status_code(), 200);
    let document: Value = response.json();
    assert!(document["paths"]["/api/schemas"]["get"].is_object());
    for path in [
        "/api/workspace/embedding-provider",
        "/api/schema-forks",
        "/api/compute/nodes",
        "/api/marketplace",
        "/api/stripe/webhook",
        "/auth/oauth/status",
    ] {
        assert_eq!(!document["paths"][path].is_null(), served, "{path}");
    }
    assert_eq!(
        document["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|item| item.as_object().unwrap().values())
            .any(|operation| operation["tags"] == json!(["enterprise"])),
        served
    );
}

#[tokio::test]
async fn routes_and_openapi_follow_the_licence_without_a_restart() {
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        assert_enterprise_surface(&request, false).await;
        install_licence(&ctx, "pro");
        assert_enterprise_surface(&request, true).await;
        expire(&ctx);
        assert_enterprise_surface(&request, false).await;
    })
    .await;
}

/// Stored enterprise settings and already queued work fall back to the community behaviour.
#[tokio::test]
async fn expiry_stops_applying_stored_settings_and_keeps_them() {
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}})).await;
        crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":"example"}})).await;
        let latest_reindex = async || {
            use sea_orm::QueryOrder;
            queue_job_lifecycles::Entity::find()
                .filter(queue_job_lifecycles::Column::WorkspaceId.eq(tenant.workspace_id))
                .filter(queue_job_lifecycles::Column::JobName.eq("reindex"))
                .order_by_desc(queue_job_lifecycles::Column::EnqueueAt)
                .one(&ctx.db).await.unwrap().expect("a reindex job")
        };
        // The override differs from the deployment provider in model and size, so expiry changes the vectors' identity.
        let (default, _default_server, default_inputs) = crate::http_stub::keyword_provider(8).await;
        let (_, own_server, own_inputs) = crate::http_stub::keyword_provider(16).await;
        ctx.shared_store.insert::<Arc<dyn EmbeddingProvider>>(default.clone());
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url": own_server.url, "model": "own-model", "api_key": "own-key",
                "dimensions": 16, "send_dimensions_param": false}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        finish_job(&ctx, latest_reindex().await.id, "completed", None).await;
        let calls = |inputs: &std::sync::Mutex<Vec<String>>| inputs.lock().unwrap().len();
        assert_eq!(calls(&default_inputs), 0);

        let mut configured = ctx.clone();
        let mut settings = configured.config.settings::<Value>().unwrap();
        settings["worker_targets"] = json!([WorkerTarget::Tenant(tenant.tenant_id).tag()]);
        configured.config.settings = Some(settings);
        yorishiro::edition::ee::models::workspace_worker_classes::set(
            &configured, tenant.workspace_id, WorkerClass::TenantPrivate,
        ).await.unwrap();
        request.post("/api/migration-jobs/reindex").add_header("Authorization", &auth)
            .await.assert_status(axum::http::StatusCode::ACCEPTED);
        let queued = latest_reindex().await;
        assert_eq!(queued.worker_class, WorkerClass::TenantPrivate.as_db_str());

        let policy = ctx.shared_store.get::<Arc<dyn QueuePolicy>>().unwrap();
        assert_eq!(policy.start_objective_seconds("pro"), Some(60));
        expire(&ctx);
        assert_eq!(policy.start_objective_seconds("pro"), None);

        // The queued job keeps its target, but runs whole with the deployment provider.
        let own_calls = calls(&own_inputs);
        finish_job(&ctx, queued.id, "completed", None).await;
        assert!(calls(&default_inputs) > 0);
        assert_eq!(calls(&own_inputs), own_calls);
        assert_eq!(compute_chunks::Entity::find().count(&ctx.db).await.unwrap(), 0);

        yorishiro::workers::reindex::enqueue_reindex(&ctx, tenant.workspace_id, None).await.unwrap();
        assert_eq!(latest_reindex().await.worker_class, WorkerClass::Shared.as_db_str());

        // The stored settings are still there once a licence returns.
        install_licence(&ctx, "pro");
        let provider = request.get("/api/workspace/embedding-provider").add_header("Authorization", &auth).await;
        assert_eq!(provider.json::<Value>()["base_url"], own_server.url);
        let class = request.get("/api/workspace/worker-class").add_header("Authorization", &auth).await;
        assert_eq!(class.json::<Value>()["worker_class"], "tenant_private");
    })
    .await;
}

#[tokio::test]
async fn enterprise_tasks_require_a_licence() {
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |_request, ctx| async move {
        let run = async |task: &str| {
            let id = Uuid::now_v7().to_string();
            let vars = Vars::from_cli_args(vec![
                ("workspace_id".into(), id.clone()),
                ("node_id".into(), id),
            ]);
            loco_rs::boot::run_task::<App>(&ctx, Some(&task.to_owned()), &vars)
                .await
                .map_err(|error| error.to_string())
        };
        let tasks = [
            "inspect_credit_reservations",
            "inspect_compute_node",
            "seed_official_templates",
        ];
        for task in tasks {
            let error = run(task).await.expect_err(task);
            assert!(error.contains("licence"), "{task}: {error}");
        }
        install_licence(&ctx, "pro");
        for task in tasks {
            if let Err(error) = run(task).await {
                assert!(!error.contains("licence"), "{task}: {error}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn official_templates_are_published_only_with_a_licence() {
    if !crate::require_postgres_backend() {
        return;
    }
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |_request, ctx| async move {
        let published = async || {
            template_versions::Entity::find()
                .count(&ctx.db)
                .await
                .unwrap()
        };
        assert_eq!(published().await, 0);
        install_licence(&ctx, "pro");
        loco_rs::boot::run_app::<App>(&loco_rs::boot::StartMode::ServerOnly, ctx.clone())
            .await
            .expect("start again with a licence");
        assert!(published().await > 0);
    })
    .await;
}

#[tokio::test]
async fn invalid_enterprise_settings_do_not_stop_an_unlicensed_start() {
    let overrides = [
        unlicensed(),
        ("initializers.plan_policy_enabled", "maybe".into()),
        ("initializers.worker_admission.shared", "many".into()),
        ("initializers.compute_daily_token_limits", "{".into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |_request, ctx| async move {
        let policy = concurrency_for(&ctx, Uuid::now_v7(), WorkerClass::Official)
            .await
            .unwrap();
        assert_eq!((policy.plan.as_str(), policy.limit), ("community", None));
    })
    .await;
}

/// A provider resolved while licensed must not publish after expiry; the reindex resolves the deployment provider instead.
#[tokio::test]
async fn a_reindex_crossing_expiry_publishes_with_the_deployment_provider() {
    assert_reindex_crossing_expiry(1).await;
}

/// The records left after expiry never reach the stored endpoint, and their refusal does not fail the job.
#[tokio::test]
async fn a_lapsed_licence_stops_requests_to_the_stored_endpoint() {
    assert_reindex_crossing_expiry(2).await;
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn assert_reindex_crossing_expiry(entities: usize) {
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}})).await;
        let latest_reindex = async || {
            use sea_orm::QueryOrder;
            queue_job_lifecycles::Entity::find()
                .filter(queue_job_lifecycles::Column::WorkspaceId.eq(tenant.workspace_id))
                .filter(queue_job_lifecycles::Column::JobName.eq("reindex"))
                .order_by_desc(queue_job_lifecycles::Column::EnqueueAt)
                .one(&ctx.db).await.unwrap().expect("a reindex job")
        };
        let (default, _default_server, default_inputs) = crate::http_stub::keyword_provider(8).await;
        ctx.shared_store.insert::<Arc<dyn EmbeddingProvider>>(default);
        let late_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        // The workspace's own endpoint lets the licence lapse while it computes, once armed.
        let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lapse = (armed.clone(), late_requests.clone(), ctx.clone());
        let own_server = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let (armed, late_requests, ctx) = lapse.clone();
                async move {
                    if armed.load(std::sync::atomic::Ordering::SeqCst) {
                        late_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        expire(&ctx);
                    }
                    crate::http_stub::embeddings(&body, |_| vec![1.0; 16])
                }
            }),
        ))
        .await;
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url": own_server.url, "model": "own-model", "api_key": "own-key",
                "dimensions": 16, "send_dimensions_param": false}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        finish_job(&ctx, latest_reindex().await.id, "completed", None).await;
        for _ in 0..entities {
            crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":"example"}})).await;
        }
        // The entities' own embedding jobs must not be what lets the licence lapse.
        let syncs = queue_job_lifecycles::Entity::find()
            .filter(queue_job_lifecycles::Column::WorkspaceId.eq(tenant.workspace_id))
            .filter(queue_job_lifecycles::Column::JobName.eq("embedding_sync"))
            .all(&ctx.db).await.unwrap();
        assert_eq!(syncs.len(), entities);
        for sync in syncs {
            finish_job(&ctx, sync.id, "completed", None).await;
        }

        request.post("/api/migration-jobs/reindex").add_header("Authorization", &auth)
            .await.assert_status(axum::http::StatusCode::ACCEPTED);
        armed.store(true, std::sync::atomic::Ordering::SeqCst);
        finish_job(&ctx, latest_reindex().await.id, "completed", None).await;

        assert_eq!(late_requests.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(default_inputs.lock().unwrap().len(), entities);
        let workspace = workspace_workspaces::Entity::find_by_id(tenant.workspace_id)
            .one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(workspace.embedding_dimensions, Some(8));

        install_licence(&ctx, "pro");
        let provider = request.get("/api/workspace/embedding-provider").add_header("Authorization", &auth).await;
        assert_eq!(provider.json::<Value>()["base_url"], own_server.url);
    })
    .await;
}

#[tokio::test]
async fn a_tools_cursor_outlives_the_licence() {
    use crate::controllers::mcp::{initialize, mcp_page, tool_inventory};

    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let session = initialize(&request, &tenant.api_key).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let list = async |cursor: Option<String>| {
            let params = cursor.map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
            mcp_page(&request, &session, &auth, 2, "tools/list", params).await
        };
        let names = async || {
            let mut names = Vec::new();
            let mut cursor = None;
            loop {
                let page = list(cursor).await;
                names.extend(
                    tool_inventory(&page)
                        .iter()
                        .map(|tool| tool["name"].as_str().unwrap().to_owned()),
                );
                cursor = page["result"]["nextCursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    return names;
                }
            }
        };
        let licensed = names().await;
        expire(&ctx);
        let community = names().await;
        let gated = licensed
            .iter()
            .find(|name| !community.contains(name))
            .expect("an enterprise tool");

        let page = list(Some(format!("tools:{gated}"))).await;
        let resumed = tool_inventory(&page)[0]["name"].as_str().unwrap();
        assert_eq!(
            Some(resumed),
            community
                .iter()
                .find(|name| *name > gated)
                .map(String::as_str)
        );
        let unknown = list(Some("tools:no_such_tool".into())).await;
        assert!(
            unknown["error"]["message"]
                .as_str()
                .unwrap()
                .contains("invalid tools cursor"),
            "{unknown}"
        );
    })
    .await;
}

#[tokio::test]
async fn community_templates_of_other_tenants_are_shared_only_while_licensed() {
    boot_request_with::<App, _, _>(&[unlicensed()], |request, ctx| async move {
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        let foreign = crate::requests::fixtures::foreign_community_template(&ctx).await;
        crate::requests::fixtures::assert_template_shared(&request, &tenant.api_key, foreign, true)
            .await;

        expire(&ctx);
        crate::requests::fixtures::assert_template_shared(
            &request,
            &tenant.api_key,
            foreign,
            false,
        )
        .await;

        // A schema already created from the shared template, and the tenant's fork of it, keep working.
        let schemas = request
            .get("/api/schemas")
            .add_header("Authorization", &auth)
            .await;
        schemas.assert_status_ok();
        assert!(
            schemas.text().contains("foreign-template"),
            "{}",
            schemas.text()
        );
        let library = request
            .get("/api/template-library?limit=200")
            .add_header("Authorization", &auth)
            .await;
        assert!(library.text().contains("rest-true"), "{}", library.text());
        let official = yorishiro::models::template_templates::seed_official_library(&ctx.db)
            .await
            .unwrap()[0]
            .id;
        request
            .get(&format!("/api/template-library/{official}"))
            .add_header("Authorization", &auth)
            .await
            .assert_status_ok();
    })
    .await;
}

/// Vectors from the workspace's own endpoint are not comparable with the deployment's, although model, width and prefix agree.
#[tokio::test]
async fn a_lapse_replaces_vectors_from_another_endpoint_and_a_new_licence_brings_them_back() {
    assert_vector_source_follows_the_licence(false).await;
}

#[tokio::test]
async fn an_own_endpoint_that_is_the_deployment_endpoint_is_not_reindexed() {
    assert_vector_source_follows_the_licence(true).await;
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn assert_vector_source_follows_the_licence(same_endpoint: bool) {
    const MODEL: &str = "shared-model";
    let (deployment, deployment_server, deployment_inputs) =
        crate::http_stub::keyword_provider(8).await;
    let (_, own_server, _) = crate::http_stub::keyword_provider(8).await;
    let own_url = if same_endpoint {
        deployment_server.url.clone()
    } else {
        own_server.url.clone()
    };
    drop(deployment);
    let overrides = [
        unlicensed(),
        (
            "settings.embedding.base_url",
            deployment_server.url.clone().into(),
        ),
        ("settings.embedding.model", MODEL.into()),
        ("settings.embedding.dimensions", 8.into()),
    ];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        ctx.shared_store
            .insert::<Arc<dyn EmbeddingProvider>>(Arc::new(crate::http_stub::openai_provider(
                &deployment_server.url,
                MODEL,
                8,
            )));
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let workspace = tenant.workspace_id;
        let auth = format!("Bearer {}", tenant.api_key);
        with_shared_worker(&ctx, Box::pin(async {
        let idle = async || {
            crate::requests::jobs::wait_until("embedding jobs", std::time::Duration::from_secs(30), || async {
                for job in ["reindex", "startup_reindex", "embedding_sync"] {
                    if crate::has_active_job(&ctx.db, job, workspace).await.unwrap() {
                        return None;
                    }
                }
                Some(())
            })
            .await;
        };
        let stamp = async || {
            workspace_workspaces::Entity::find_by_id(workspace)
                .one(&ctx.db)
                .await
                .unwrap()
                .unwrap()
        };
        // A scan is what the scheduler runs; answers whether it queued a reindex.
        let scan = async || {
            let before = stamp().await.embedding_revision;
            yorishiro::workers::startup_reindex::run_metadata_scan(&ctx)
                .await
                .unwrap();
            idle().await;
            stamp().await.embedding_revision != before
        };
        let search = async || request.get("/api/search?query_text=alpha").add_header("Authorization", &auth).await;

        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}})).await;
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url": own_url, "model": MODEL, "api_key": "own-key",
                "dimensions": 8, "send_dimensions_param": false}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        idle().await;
        crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":"alpha"}})).await;
        idle().await;
        let recorded = (!same_endpoint).then(|| own_url.clone());
        assert_eq!(stamp().await.embedding_source, recorded);
        search().await.assert_status_ok();
        assert!(!scan().await, "nothing differs while licensed");

        expire(&ctx);
        if !same_endpoint {
            // Before any reindex, the deployment's query vector must not rank the stored ones.
            search().await.assert_status(axum::http::StatusCode::SERVICE_UNAVAILABLE);
        }
        let sent = deployment_inputs.lock().unwrap().len();
        assert_eq!(scan().await, !same_endpoint);
        if !same_endpoint {
            assert!(deployment_inputs.lock().unwrap().len() > sent);
        }
        assert_eq!(stamp().await.embedding_source, None);
        search().await.assert_status_ok();
        assert!(!scan().await);

        install_licence(&ctx, "pro");
        assert_eq!(scan().await, !same_endpoint);
        assert_eq!(stamp().await.embedding_source, recorded);
        search().await.assert_status_ok();
        let kept = request.get("/api/workspace/embedding-provider").add_header("Authorization", &auth).await;
        assert_eq!(kept.json::<Value>()["base_url"], own_url);

        }))
        .await;
    })
    .await;
}

/// Runs `body` beside a shared-target worker, which is shut down even when an assertion fails.
async fn with_shared_worker(ctx: &AppContext, body: impl Future<Output = ()>) {
    let mut worker_ctx = ctx.clone();
    let tag = WorkerTarget::Shared.queue();
    let queue = crate::requests::jobs::queue_for_tag(&mut worker_ctx, tag.clone()).await;
    let running = queue.clone();
    let worker = tokio::spawn(async move { running.run(vec![tag]).await });
    let result = std::panic::AssertUnwindSafe(body).catch_unwind().await;
    App::on_shutdown(&worker_ctx).await;
    let shutdown = queue.shutdown();
    let joined = tokio::time::timeout(std::time::Duration::from_secs(10), worker).await;
    let closed = queue.close().await;
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
    shutdown.expect("shutdown worker queue");
    joined
        .expect("drain worker")
        .expect("join worker")
        .expect("run worker");
    closed.expect("close drained worker queue");
}

/// The licence lapses while the workspace's own endpoint embeds the query, and the stored vectors are the deployment's.
#[tokio::test]
async fn a_query_embedded_before_a_lapse_does_not_rank_deployment_vectors() {
    assert_search_across_a_lapse(8).await;
}

/// The deployment provider cannot embed a query for wider stored vectors, which the reindex is about to replace.
#[tokio::test]
async fn auto_search_falls_back_while_another_endpoints_vectors_await_reindex() {
    assert_search_across_a_lapse(16).await;
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn assert_search_across_a_lapse(own_width: usize) {
    const MODEL: &str = "shared-model";
    let overrides = [unlicensed()];
    boot_request_with::<App, _, _>(&overrides, |request, ctx| async move {
        let (_, deployment_server, _) = crate::http_stub::keyword_provider(8).await;
        ctx.shared_store
            .insert::<Arc<dyn EmbeddingProvider>>(Arc::new(crate::http_stub::openai_provider(
                &deployment_server.url,
                MODEL,
                8,
            )));
        let lapse_during_query = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let lapse = (lapse_during_query.clone(), ctx.clone());
        let own_server = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let (armed, ctx) = lapse.clone();
                async move {
                    if armed.load(std::sync::atomic::Ordering::SeqCst) {
                        expire(&ctx);
                    }
                    crate::http_stub::embeddings(&body, |_| vec![1.0; own_width])
                }
            }),
        ))
        .await;
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let workspace = tenant.workspace_id;
        let auth = format!("Bearer {}", tenant.api_key);
        with_shared_worker(&ctx, Box::pin(async {
            crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}})).await;
            request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
                .json(&json!({"base_url": own_server.url, "model": MODEL, "api_key": "own-key",
                    "dimensions": own_width, "send_dimensions_param": false}))
                .await.assert_status(axum::http::StatusCode::NO_CONTENT);
            crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":"alpha"}})).await;
            crate::requests::jobs::wait_until("embedding jobs", std::time::Duration::from_secs(30), || async {
                for job in ["reindex", "embedding_sync"] {
                    if crate::has_active_job(&ctx.db, job, workspace).await.unwrap() {
                        return None;
                    }
                }
                Some(())
            })
            .await;
            let search = async |mode: &str| {
                request.get(&format!("/api/search?query_text=alpha&mode={mode}"))
                    .add_header("Authorization", &auth)
                    .await
            };
            search("semantic").await.assert_status_ok();
            if own_width == 8 {
                // As after a renewal that no scan has seen yet: the stored vectors are still the deployment's.
                let row = workspace_workspaces::Entity::find_by_id(workspace)
                    .one(&ctx.db).await.unwrap().unwrap();
                let mut stamped = row.into_active_model();
                stamped.embedding_source = sea_orm::Set(None);
                stamped.update(&ctx.db).await.unwrap();
                lapse_during_query.store(true, std::sync::atomic::Ordering::SeqCst);
            } else {
                expire(&ctx);
            }
            search("semantic").await.assert_status(axum::http::StatusCode::SERVICE_UNAVAILABLE);
            if own_width != 8 {
                let fallback = search("auto").await;
                fallback.assert_status_ok();
                assert_eq!(fallback.json::<Value>()["search"]["degraded"], true);
            }
        }))
        .await;
    })
    .await;
}

/// Chunks computed for one endpoint are never published once another is in effect.
#[tokio::test]
async fn a_partitioned_reindex_crossing_a_lapse_does_not_publish_the_other_endpoint() {
    use yorishiro::edition::ee::models::compute_chunks::{
        ReindexPreparation, prepare_worker_reindex, publish_reindex, try_reindex_fallback,
    };

    boot_request_with::<App, _, _>(&[unlicensed()], |request, ctx| async move {
        install_licence(&ctx, "pro");
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}})).await;
        crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":"example"}})).await;
        let mut configured = ctx.clone();
        let mut settings = configured.config.settings::<Value>().unwrap();
        settings["worker_targets"] = json!([WorkerTarget::Tenant(tenant.tenant_id).tag()]);
        configured.config.settings = Some(settings);
        let tag = WorkerTarget::Tenant(tenant.tenant_id).queue();
        let mode = loco_rs::boot::StartMode::WorkerOnly { tags: vec![tag] };
        yorishiro::workers::start::configure(&mut configured.config, &mode).unwrap();
        yorishiro::edition::ee::models::workspace_worker_classes::set(
            &configured, tenant.workspace_id, WorkerClass::TenantPrivate,
        ).await.unwrap();
        // Same model and width, so only the endpoint tells the two providers apart.
        let (deployment, _deployment_server, _) = crate::http_stub::keyword_provider(8).await;
        let (_, own_server, _) = crate::http_stub::keyword_provider(8).await;
        let model = deployment.model_name();
        ctx.shared_store.insert::<Arc<dyn EmbeddingProvider>>(deployment);
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url": own_server.url, "model": model, "api_key": "own-key",
                "dimensions": 8, "send_dimensions_param": false}))
            .await.assert_status(axum::http::StatusCode::NO_CONTENT);
        let job = request.post("/api/migration-jobs/reindex").add_header("Authorization", &auth).await;
        job.assert_status(axum::http::StatusCode::ACCEPTED);
        let parent = crate::requests::fixtures::uuid(&job.json::<Value>()["migration_job_id"]);
        let dispatch = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(parent)
            .one(&ctx.db).await.unwrap().unwrap();
        let args: yorishiro::workers::reindex::ReindexArgs = serde_json::from_value(dispatch.payload).unwrap();
        let invoker = args.actor.unwrap();
        let actor = yorishiro::models::access_keys::AuthContext {
            access_key_id: invoker.access_key_id,
            tenant_id: invoker.tenant_id,
            workspace_id: Some(args.workspace_id),
            user_id: invoker.user_id,
        };
        let prepare = async || match prepare_worker_reindex(&configured, &actor, parent).await.unwrap() {
            ReindexPreparation::Ready(chunks) => chunks,
            other => panic!("expected chunks, got {other:?}"),
        };

        let own_chunks = prepare().await;
        assert!(try_reindex_fallback(&configured, &actor, own_chunks[0]).await.unwrap());
        expire(&ctx);
        publish_reindex(&configured, &actor, parent).await.expect_err("chunks of the other endpoint");
        let reissued = prepare().await;
        assert_ne!(reissued, own_chunks, "the next attempt starts over");

        // A chunk issued before endpoints were recorded may hold either one's vectors.
        let mut chunk = compute_chunks::Entity::find_by_id(reissued[0])
            .one(&ctx.db).await.unwrap().unwrap();
        chunk.split.as_object_mut().unwrap().remove("source").expect("a recorded endpoint");
        let split = chunk.split.clone();
        let mut legacy = chunk.into_active_model();
        legacy.split = sea_orm::Set(split);
        legacy.update(&ctx.db).await.unwrap();
        let latest = prepare().await;
        assert_ne!(latest, reissued, "an unknown endpoint is not reused");

        // A second run of the same job, after its lease lapsed, publishes what is already published.
        assert!(try_reindex_fallback(&configured, &actor, latest[0]).await.unwrap());
        let vectors = async || {
            yorishiro::models::entity_embeddings::Entity::find()
                .count(&ctx.db)
                .await
                .unwrap()
        };
        assert!(publish_reindex(&configured, &actor, parent).await.unwrap());
        assert_eq!(vectors().await, 1);
        assert!(publish_reindex(&configured, &actor, parent).await.unwrap());
        assert_eq!(vectors().await, 1, "the published index is kept");
    })
    .await;
}
