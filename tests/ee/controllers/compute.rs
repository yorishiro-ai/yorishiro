use std::sync::Arc;
use std::time::Duration;

use axum::http::{StatusCode, header};
use loco_rs::{TestServer, app::AppContext};
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use uuid::Uuid;

use yorishiro::App;
use yorishiro::edition::ee::data::compute_daily_limits::DailyTokenLimits;
use yorishiro::edition::ee::models::compute_chunks::{
    SYNTHETIC_REINDEX_MODEL, SyntheticReindexVerifier,
};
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
    prepare_workspace_with(request, ctx, tenant, auth, "private", "example").await;
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn prepare_workspace_with(
    request: &TestServer,
    ctx: &AppContext,
    tenant: &TestTenant,
    auth: &str,
    model: &str,
    title: &str,
) {
    request.post("/api/schemas").add_header("Authorization", auth)
            .json(&json!({"name":"notes","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
    request
        .post("/api/entities")
        .add_header("Authorization", auth)
        .json(&json!({"schema_name":"notes","entity_type":"note","data":{"title":title}}))
        .await
        .assert_status(StatusCode::CREATED);
    let provider: Arc<dyn EmbeddingProvider> =
        Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://127.0.0.1:1".into(),
            api_key: "test".into(),
            model: model.into(),
            dimensions: if model == SYNTHETIC_REINDEX_MODEL {
                384
            } else {
                2
            },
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

#[tokio::test]
async fn synthetic_reindex_rest_stores_only_the_recomputed_vector() {
    verify_synthetic_reindex_rest(None).await;
}

#[tokio::test]
#[ignore = "requires the pinned WASM benchmark artifacts, Node.js, bubblewrap and user systemd"]
#[expect(
    clippy::disallowed_methods,
    reason = "The opt-in test reads the local benchmark directory"
)]
async fn synthetic_reindex_rest_uses_pinned_wasm() {
    let assets = std::path::PathBuf::from(
        std::env::var_os("YORISHIRO_WASM_BENCHMARK_DIR")
            .expect("set YORISHIRO_WASM_BENCHMARK_DIR to the prepared benchmark directory"),
    );
    let manifest = std::fs::read(assets.join("artifacts.sha256")).unwrap();
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &manifest);
    assert_eq!(
        hex::encode(digest.as_ref()),
        "40848aaa8f79cd76dc70712c31eb3ab2312c231f07958376fae4d88a7bccad13"
    );
    let output = std::process::Command::new("sha256sum")
        .args(["--check", "artifacts.sha256"])
        .current_dir(&assets)
        .output()
        .expect("verify the pinned model, tokenizer and WASM files");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    verify_synthetic_reindex_rest(Some(assets)).await;
}

async fn wasm_fixture(assets: std::path::PathBuf) -> Vec<f32> {
    tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "-p",
                "MemoryMax=1G",
                "-p",
                "CPUQuota=100%",
                "-p",
                "TasksMax=32",
                "timeout",
                "--kill-after=1s",
                "10s",
                "bwrap",
                "--unshare-net",
                "--ro-bind",
                "/",
                "/",
                "--dev",
                "/dev",
                "--proc",
                "/proc",
                "node",
                "--input-type=module",
                "--eval",
                include_str!("wasm_reindex_fixture.mjs"),
            ])
            .current_dir(assets)
            .output()
            .expect("launch the isolated WASM fixture");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("WASM fixture vector")
    })
    .await
    .unwrap()
}

#[expect(
    clippy::future_not_send,
    reason = "The in-process test client is not Send"
)]
async fn verify_synthetic_reindex_rest(assets: Option<std::path::PathBuf>) {
    use sea_orm::{DatabaseBackend, QuerySelect, entity::prelude::PgVector};
    use yorishiro::models::_entities::compute_chunk_results::{Column, Entity};

    let expected = if let Some(path) = &assets {
        wasm_fixture(path.clone()).await
    } else {
        let mut vector = vec![0.0; 384];
        vector[0] = 1.0;
        vector
    };
    let stub_vector = expected.clone();
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let auth = format!("Bearer {}", tenant.api_key);
        prepare_workspace_with(&request, &ctx, &tenant, &auth, SYNTHETIC_REINDEX_MODEL, "A note about a green bicycle.").await;
        let verifier = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                let assets = assets.clone();
                let stub_vector = stub_vector.clone();
                async move {
                    assert_eq!(body["input"], json!(["document: title: A note about a green bicycle."]));
                    let vector = if let Some(path) = assets { wasm_fixture(path).await } else { stub_vector };
                    axum::Json(json!({"data":[{"index":0,"embedding":vector}]}))
                }
            }),
        )).await;
        let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: verifier.url.clone(), api_key: "fixture".into(),
            model: SYNTHETIC_REINDEX_MODEL.into(), dimensions: 384, send_dimensions_param: false,
            query_instruction: String::new(), document_prefix: "document: ".into(),
        });
        let node = request.post("/api/compute/nodes").add_header("Authorization", &auth)
            .json(&json!({"model": SYNTHETIC_REINDEX_MODEL, "capacity": 1})).await;
        node.assert_status_ok();
        let session = node.json::<Value>();
        let parent = enqueue_reindex(&request, &tenant.api_key).await;
        let status = format!("/api/migration-jobs/{parent}");
        tokio::join!(biased; async {
            let chunk_id = wait_until("synthetic reindex chunk", Duration::from_secs(10), || async {
                let next = request.post("/api/compute/chunks/next").add_header("Authorization", &auth).json(&session).await;
                next.assert_status_ok();
                next.json::<Option<Uuid>>()
            }).await;
            let claim = format!("/api/compute/chunks/{chunk_id}/claim");
            let unavailable = request.post(&claim).add_header("Authorization", &auth).json(&session).await;
            unavailable.assert_status_ok();
            assert!(unavailable.json::<Value>().is_null());
            ctx.shared_store.insert(SyntheticReindexVerifier(Arc::new(provider)));
            let work = request.post(&claim).add_header("Authorization", &auth).json(&session).await;
            work.assert_status_ok();
            let work = work.json::<Value>();
            let input = &work["inputs"][0];
            let entity_id = serde_json::from_value::<Uuid>(input["entity_id"].clone()).unwrap();
            let endpoint = "/api/compute/chunks/submit";
            let mut reported = expected.clone();
            reported[0] += 0.1;
            let mut submitted = json!({"session":session,"chunk_id":chunk_id,"attempt":work["attempt"],"model":work["model"],
                "vectors":[{"entity_id":entity_id,"sync_token":input["sync_token"],"vector":reported}]});
            request.post(endpoint).json(&submitted).await.assert_status(StatusCode::UNAUTHORIZED);
            request.post(endpoint).add_header("Authorization", &auth).json(&submitted).await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
            let saved = || Entity::find_by_id((chunk_id, entity_id)).select_only().column(Column::Embedding);
            assert!(Entity::find_by_id((chunk_id, entity_id)).select_only().column(Column::EmbeddingSyncToken).into_tuple::<String>()
                .one(&ctx.db).await.unwrap().is_none());
            reported[0] = expected[0] + 0.000_000_5;
            assert_ne!(reported[0].to_bits(), expected[0].to_bits());
            submitted["vectors"][0]["vector"] = json!(reported);
            let accepted = request.post(endpoint).add_header("Authorization", &auth).json(&submitted).await;
            accepted.assert_status_ok();
            assert!(accepted.json::<bool>());
            if ctx.db.get_database_backend() == DatabaseBackend::Sqlite {
                let bytes = saved().into_tuple::<Vec<u8>>().one(&ctx.db).await.unwrap().unwrap();
                assert_eq!(bytes, yorishiro::db::sqlite_vec_blob(&expected));
            } else {
                let vector = saved().into_tuple::<PgVector>().one(&ctx.db).await.unwrap().unwrap();
                assert_eq!(vector.as_slice(), expected.as_slice());
            }
        }, finish_via_api(&request, &ctx, parent, &tenant.api_key, &status));
    }).await;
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

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "One queue run exercises admission, retry, and completion against the same reservation"
)]
async fn reindex_node_claim_replays_and_submits_once() {
    boot_request::<App, _, _>(|request, ctx| async move {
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
