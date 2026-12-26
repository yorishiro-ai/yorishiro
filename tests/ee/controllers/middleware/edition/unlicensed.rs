//! An enterprise build without an active licence: no enterprise route, document entry, task, stored setting or configuration applies.

use std::sync::Arc;

use loco_rs::app::AppContext;
use loco_rs::{TestServer, task::Vars};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::App;
use yorishiro::edition::ee::controllers::middleware::edition::{LicenceClaims, LicenceState};
use yorishiro::models::_entities::{compute_chunks, template_versions};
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
        ("delete", "/api/workspace/embedding-provider".to_owned()),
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
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(axum::http::StatusCode::CREATED);
        request.post("/api/entities").add_header("Authorization", &auth)
            .json(&json!({"entity_type":"note","data":{"title":"example"}}))
            .await.assert_status(axum::http::StatusCode::CREATED);
        let latest_reindex = async || {
            use sea_orm::QueryOrder;
            queue_job_lifecycles::Entity::find()
                .filter(queue_job_lifecycles::Column::WorkspaceId.eq(tenant.workspace_id))
                .filter(queue_job_lifecycles::Column::JobName.eq("reindex"))
                .order_by_desc(queue_job_lifecycles::Column::EnqueueAt)
                .one(&ctx.db).await.unwrap().expect("a reindex job")
        };
        // The override shares the deployment provider's identity: the base still compares stored vectors with the stored override row, so a differing one cannot publish.
        let (default, _default_server, default_inputs) = crate::http_stub::keyword_provider(8).await;
        let (_, own_server, own_inputs) = crate::http_stub::keyword_provider(8).await;
        ctx.shared_store.insert::<Arc<dyn EmbeddingProvider>>(default.clone());
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url": own_server.url, "model": default.model_name(), "api_key": "own-key",
                "dimensions": 8, "send_dimensions_param": false}))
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
