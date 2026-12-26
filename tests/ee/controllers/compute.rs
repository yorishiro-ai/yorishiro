use std::sync::Arc;
use std::time::Duration;

use axum::http::{StatusCode, header};
use loco_rs::{TestServer, app::AppContext};
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use uuid::Uuid;

use yorishiro::App;
use yorishiro::edition::ee::data::compute_daily_limits::DailyTokenLimits;
use yorishiro::edition::ee::models::workspace_worker_classes;
use yorishiro::models::{compute_daily_token_usage, queue_job_lifecycles};
use yorishiro::services::embedding::{
    EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
};
use yorishiro::workers::{embedding_sync::WorkerClass, target::WorkerTarget};

use crate::controllers::mcp::{initialize, mcp_call, tool_result_json};
use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
    jobs::{finish_via_api, wait_until},
};

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn prepare_workspace(
    request: &TestServer,
    ctx: &AppContext,
    tenant: &TestTenant,
    auth: &str,
) {
    request.post("/api/schemas").add_header("Authorization", auth)
            .json(&json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
    request
        .post("/api/entities")
        .add_header("Authorization", auth)
        .json(&json!({"entity_type":"note","data":{"title":"example"}}))
        .await
        .assert_status(StatusCode::CREATED);
    let provider: Arc<dyn EmbeddingProvider> =
        Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://127.0.0.1:1".into(),
            api_key: "test".into(),
            model: "private".into(),
            dimensions: 2,
            send_dimensions_param: false,
            query_instruction: String::new(),
            document_prefix: "document: ".into(),
        }));
    ctx.shared_store.insert(provider);
    let mut configured = ctx.clone();
    let mut settings = configured.config.settings::<Value>().unwrap();
    settings["worker_targets"] = json!([WorkerTarget::Tenant(tenant.tenant_id).tag()]);
    configured.config.settings = Some(settings);
    workspace_worker_classes::set(&configured, tenant.workspace_id, WorkerClass::TenantPrivate)
        .await
        .unwrap();
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn enqueue_reindex(request: &TestServer, key: &str) -> Uuid {
    let mcp = initialize(request).await;
    let job = mcp_call(
        request,
        &mcp,
        key,
        2,
        "tools/call",
        json!({"name":"reindex_workspace","arguments":{}}),
    )
    .await;
    assert_eq!(job["result"]["isError"], false, "{job}");
    serde_json::from_value(tool_result_json(&job)["migration_job_id"].clone()).unwrap()
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn assert_node_slots(
    request: &TestServer,
    auth: &str,
    path: &str,
    occupied: u64,
    available: u64,
) {
    let response = request.get(path).add_header("Authorization", auth).await;
    response.assert_status(StatusCode::OK);
    let state = response.json::<Value>();
    assert_eq!(state["occupied"], occupied);
    assert_eq!(state["available"], available);
}

/// The task runs in its own process, which only a signed key can license.
/// Without one it must refuse there, and the report is read from the task's own function in this process.
async fn inspect_node(ctx: &AppContext, node_id: &str) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let mut config = ctx.config.clone();
    config.logger.enable = false;
    config.database.auto_migrate = false;
    config.database.dangerously_truncate = false;
    config.database.dangerously_recreate = false;
    std::fs::write(
        directory.path().join("development.yaml"),
        serde_yaml::to_string(&config).unwrap(),
    )
    .unwrap();
    let signed = ctx
        .config
        .initializers
        .as_ref()
        .and_then(|initializers| initializers.get("licence_key"))
        .and_then(Value::as_str)
        .is_some_and(|key| !key.is_empty());
    let vars = loco_rs::task::Vars::from_cli_args(vec![("node_id".into(), node_id.to_owned())]);
    let node_id = format!("node_id:{node_id}");
    let output = tokio::task::spawn_blocking(move || {
        std::process::Command::new(env!("CARGO_BIN_EXE_yorishiro"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("LOCO_ENV", "development")
            .env("LOCO_CONFIG_FOLDER", directory.path())
            .args(["task", "inspect_compute_node", &node_id])
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !signed {
        assert!(
            !output.status.success() && stderr.contains("licence"),
            "{stderr}"
        );
        let report = yorishiro::edition::ee::tasks::inspect_compute_node::report(ctx, &vars)
            .await
            .unwrap();
        return serde_json::from_str(&report).unwrap();
    }
    assert!(
        output.status.success(),
        "inspect_compute_node failed: {stderr}"
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "One queue run exercises admission, retry, and completion against the same reservation"
)]
async fn reindex_node_claim_replays_and_submits_once() {
    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        prepare_workspace(&request, &ctx, &tenant, &auth).await;
        let configure_limit = |limit: i64| {
            let mut config = ctx.config.clone();
            config.initializers.get_or_insert_with(Default::default).insert(
                "compute_daily_token_limits".into(),
                json!({(tenant.tenant_id.to_string()): limit}),
            );
            ctx.shared_store.insert(DailyTokenLimits::from_config(&config).unwrap());
        };
        configure_limit(5);

        let node = request.post("/api/compute/nodes").add_header("Authorization", &auth)
            .json(&json!({"model": "private", "capacity": 1})).await;
        node.assert_status(StatusCode::OK);
        let node = node.json::<Value>();
        let session = json!({"node_id": node["node_id"], "generation": node["generation"]});
        let node_path = format!("/api/compute/nodes/{}", node["node_id"].as_str().unwrap());
        assert_node_slots(&request, &auth, &node_path, 0, 1).await;
        let parent = enqueue_reindex(&request, &tenant.api_key).await;
        let status_path = format!("/api/migration-jobs/{parent}");
        tokio::join!(
            biased;
            async {
        let chunk_id = wait_until("available reindex chunk", Duration::from_secs(10), || async {
            let job = queue_job_lifecycles::Entity::find_by_id(parent)
                .one(&ctx.db).await.unwrap().unwrap();
            assert_ne!(job.status, "failed", "{:?}", job.error);
            let next = request.post("/api/compute/chunks/next").add_header("Authorization", &auth)
                .json(&session).await;
            next.assert_status(StatusCode::OK);
            next.json::<Option<Uuid>>()
        }).await;
        let path = format!("/api/compute/chunks/{chunk_id}/claim");
        request.post(&path).json(&session).await.assert_status(StatusCode::UNAUTHORIZED);
        let forged = request.post(&path).add_header("Authorization", &auth)
            .json(&json!({"node_id": node["node_id"], "generation": 999})).await;
        forged.assert_status(StatusCode::OK);
        assert!(forged.json::<Value>().is_null());
        let exhausted = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        exhausted.assert_status(StatusCode::OK);
        assert!(exhausted.json::<Value>().is_null());
        assert_node_slots(&request, &auth, &node_path, 0, 1).await;
        assert!(compute_daily_token_usage::Entity::find_by_id(chunk_id)
            .one(&ctx.db).await.unwrap().is_none());
        configure_limit(6);
        let claim = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        claim.assert_status(StatusCode::OK);
        assert_eq!(claim.headers().get(header::CACHE_CONTROL).unwrap(), "no-store");
        let work = claim.json::<Value>();
        assert_eq!(work["attempt"], 1);
        assert_eq!(work["dimensions"], 2);
        assert_eq!(work["document_prefix"], "document: ");
        assert_eq!(work["inputs"][0]["text"], "title: example");
        let usage = compute_daily_token_usage::Entity::find_by_id(chunk_id)
            .one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(usage.reserved_tokens, 6);
        assert_eq!(usage.actual_tokens, None);
        let replay = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        replay.assert_status(StatusCode::OK);
        assert_eq!(replay.json::<Value>(), work);
        assert_node_slots(&request, &auth, &node_path, 1, 0).await;
        let inspected = inspect_node(&ctx, node["node_id"].as_str().unwrap()).await;
        assert_eq!((inspected["occupied"].as_u64(), inspected["available"].as_u64()), (Some(1), Some(0)));

        let replacement = request.post("/api/compute/nodes").add_header("Authorization", &auth)
            .json(&json!({"model": "private", "capacity": 1})).await;
        replacement.assert_status(StatusCode::OK);
        let replacement = replacement.json::<Value>();
        let failure = json!({"session": session, "chunk_id": chunk_id, "attempt": work["attempt"]});
        for accepted in [true, false] {
            let reported = request.post("/api/compute/chunks/fail").add_header("Authorization", &auth)
                .json(&failure).await;
            reported.assert_status(StatusCode::OK);
            assert_eq!(reported.json::<bool>(), accepted);
        }
        let refused = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        refused.assert_status(StatusCode::OK);
        assert!(refused.json::<Value>().is_null());
        assert_node_slots(&request, &auth, &node_path, 0, 1).await;
        let session = json!({"node_id": replacement["node_id"], "generation": replacement["generation"]});
        let retried = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        retried.assert_status(StatusCode::OK);
        let previous_attempt = work["attempt"].as_i64().unwrap();
        let work = retried.json::<Value>();
        assert_eq!(work["attempt"], previous_attempt + 1);

        request.post("/api/compute/nodes/stop").add_header("Authorization", &auth)
            .json(&session).await.assert_status(StatusCode::OK);
        let stopped = request.post(&path).add_header("Authorization", &auth).json(&session).await;
        stopped.assert_status(StatusCode::OK);
        assert!(stopped.json::<Value>().is_null());
        for _ in 0..2 {
            let removed = request.post("/api/compute/nodes/remove").add_header("Authorization", &auth)
                .json(&session).await;
            removed.assert_status(StatusCode::OK);
            assert_eq!(removed.json::<Value>()["status"], "removed");
        }
        for action in ["renew", "stop", "rejoin"] {
            request.post(&format!("/api/compute/nodes/{action}")).add_header("Authorization", &auth)
                .json(&session).await.assert_status(StatusCode::CONFLICT);
        }
        let input = &work["inputs"][0];
        let submission = json!({
            "session": session, "chunk_id": chunk_id, "attempt": work["attempt"], "model": work["model"],
            "vectors": [{"entity_id": input["entity_id"], "sync_token": input["sync_token"], "vector": [1.0, 0.0]}],
        });
        for accepted in [true, false] {
            let response = request.post("/api/compute/chunks/submit").add_header("Authorization", &auth)
                .json(&submission).await;
            response.assert_status(StatusCode::OK);
            assert_eq!(response.json::<bool>(), accepted);
        }
        let usage = compute_daily_token_usage::Entity::find_by_id(chunk_id)
            .one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(usage.actual_tokens, Some(6));
        },
            finish_via_api(&request, &ctx, parent, &tenant.api_key, &status_path),
        );
    }).await;
}
