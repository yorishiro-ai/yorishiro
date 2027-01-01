use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
use axum::http::StatusCode;
#[cfg(feature = "enterprise")]
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::sync::Arc;
#[cfg(feature = "enterprise")]
use uuid::Uuid;
use yorishiro::App;
use yorishiro::services::embedding::EmbeddingProvider;
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::reindex::ReindexArgs;

use crate::tasks::resync_embeddings::deliveries;

#[tokio::test]
async fn rejects_a_missing_queue_before_dispatch() {
    use uuid::Uuid;
    use yorishiro::workers::reindex::enqueue_reindex;

    boot_request::<App, _, _>(|_request, mut ctx| async move {
        ctx.queue_provider = None;
        let error = enqueue_reindex(&ctx, Uuid::now_v7(), None)
            .await
            .expect_err("missing queue must fail");
        assert_eq!(error.to_string(), "no queue provider configured");
    })
    .await;
}

#[cfg(feature = "enterprise")]
async fn record_delivery(ctx: &loco_rs::app::AppContext, workspace_id: Uuid) -> Uuid {
    yorishiro::workers::reindex::enqueue_reindex(ctx, workspace_id, None)
        .await
        .expect("enqueue reindex through production outbox")
        .parse()
        .expect("lifecycle UUID")
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn disabled_provider_is_a_terminal_worker_error() {
    boot_request::<App, _, _>(|request, ctx| async move {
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
        let provider = yorishiro::services::embedding::build_embedding_provider(&settings)
            .await
            .expect("build disabled production provider");
        ctx.shared_store.insert(provider);
        let expected_error = "no embedding provider is configured";
        let TestTenant {
            workspace_id,
            api_key,
            ..
        } = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let lifecycle_id = record_delivery(&ctx, workspace_id).await;
        crate::requests::jobs::finish_job(&ctx, lifecycle_id, "failed", None).await;
        let lifecycle = yorishiro::models::queue_job_lifecycles::Entity::find_by_id(lifecycle_id)
            .one(&ctx.db)
            .await
            .expect("read terminal lifecycle")
            .expect("lifecycle exists");
        assert_eq!(lifecycle.status, "failed");
        assert!(
            lifecycle
                .error
                .as_deref()
                .is_some_and(|error| error.contains(expected_error)),
            "error={:?}, expected substring={expected_error}",
            lifecycle.error
        );
        let response = request
            .get(&format!("/api/migration-jobs/{lifecycle_id}"))
            .add_header("Authorization", format!("Bearer {api_key}"))
            .await;
        response.assert_status(StatusCode::OK);
        assert_eq!(
            response.json::<serde_json::Value>()["error"],
            "No embedding provider is configured."
        );
    })
    .await;
}

#[cfg(feature = "enterprise")]
#[tokio::test]
async fn a_failed_reindex_names_every_entity_it_could_not_prepare_in_the_trail() {
    use axum::{Json, Router, http::StatusCode, routing::post};
    use loco_rs::bgworker::BackgroundWorker;
    use serde_json::{Value, json};
    use yorishiro::workers::reindex::{ReindexArgs, ReindexWorker};

    boot_request::<App, _, _>(|request, ctx| async move {
        crate::requests::require_licence(&ctx);
        let setup = TestTenant::create(
            &request,
            &ctx,
            TenantArgs::default(),
        ).await;
        let auth = format!("Bearer {}", setup.api_key);
        crate::requests::fixtures::create_schema(&request, &auth, &json!({"name":"failing","entity_types":{"note":{"fields":{
                "title":{"type":"string","x-embed":true}
            }}}})).await;
        let mut entities = Vec::new();
        for title in ["fine", "too long"] {
            let created = crate::requests::fixtures::create_entity(&request, &auth, &json!({"entity_type":"note","data":{"title":title}})).await;
            entities.push((title, created["entity_id"].as_str().unwrap().to_owned()));
        }
        let endpoint = crate::http_stub::HttpStub::start(Router::new().route("/embeddings", post(
            |Json(body): Json<Value>| async move {
                if body["input"][0].as_str().is_some_and(|text| text.contains("too long")) {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":"input too long"})));
                }
                (StatusCode::OK, Json(json!({"data":[{"index":0,"embedding":[1.0,0.0,0.0,0.0]}]})))
            },
        ))).await;
        request.put("/api/workspace/embedding-provider").add_header("Authorization", &auth)
            .json(&json!({"base_url":endpoint.url,"model":"limited","api_key":"test-key","dimensions":4}))
            .await.assert_status(StatusCode::NO_CONTENT);
        let job = request.post("/api/migration-jobs/reindex").add_header("Authorization", &auth).await;
        let id = crate::requests::fixtures::uuid(&job.json::<Value>()["migration_job_id"]);
        let dispatch = yorishiro::models::_entities::queue_job_dispatch_outbox::Entity::find_by_id(id)
            .one(&ctx.db).await.unwrap().unwrap();
        let args: ReindexArgs = serde_json::from_value(dispatch.payload).unwrap();
        assert!(ReindexWorker::build(&ctx).perform(args).await.is_err());

        let row = yorishiro::models::api_events::Entity::find()
            .filter(yorishiro::models::_entities::api_events::Column::EventName.eq("reindex.entities"))
            .one(&ctx.db).await.unwrap().expect("a row naming the failed entities");
        assert_eq!(row.job_id, Some(id));
        let failed = row.resources.as_array().unwrap();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0]["detail"]["entity_id"], entities[1].1);
        assert!(failed[0]["error_code"].is_string());
    }).await;
}

#[tokio::test]
async fn reindex_queues_one_job_for_the_workspace() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let workspace = tenant.workspace_id;
        let key =
            crate::requests::fixtures::issue_access_key(&ctx, workspace, tenant.owner_id).await;
        request
            .post("/api/migration-jobs/reindex")
            .add_header("Authorization", format!("Bearer {key}"))
            .await
            .assert_status(StatusCode::ACCEPTED);

        let reindexes = deliveries(&ctx, workspace).await;
        assert_eq!(reindexes.len(), 1);
        let args: ReindexArgs = serde_json::from_value(reindexes[0].clone()).unwrap();
        assert_eq!(args.workspace_id, workspace);
        assert_eq!(args.worker_class, WorkerClass::Shared);
        assert!(
            ctx.shared_store
                .get::<Arc<dyn EmbeddingProvider>>()
                .is_none()
        );
    })
    .await;
}
