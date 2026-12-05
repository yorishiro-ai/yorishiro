use sea_orm::{DatabaseConnection, EntityTrait};
use uuid::Uuid;
use yorishiro::edition::ee::models::{compute_chunks as chunks, compute_nodes as nodes};
use yorishiro::models::{access_keys::AuthContext, queue_job_lifecycles as jobs, tenancy};
use yorishiro::workers::embedding_sync::WorkerClass;
use yorishiro::workers::target::WorkerTarget;
use yorishiro::{App, YorishiroError};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

const VERSION: &str = "model-v1";

async fn actor(db: &DatabaseConnection, tenant: &TestTenant, user_id: Uuid) -> AuthContext {
    let (key, _) = tenancy::issue_login_key(db, user_id, None, Some(tenant.tenant_id))
        .await
        .unwrap();
    AuthContext {
        access_key_id: key.id,
        tenant_id: tenant.tenant_id,
        workspace_id: Some(tenant.workspace_id),
        user_id: Some(user_id),
    }
}

async fn parent(db: &DatabaseConnection, actor: &AuthContext) -> Uuid {
    parent_named(db, actor, "compute-fixture").await
}

async fn parent_named(db: &DatabaseConnection, actor: &AuthContext, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    jobs::Entity::record_enqueue(
        db,
        jobs::Enqueue {
            id,
            job_name: name,
            worker_class: WorkerClass::Shared,
            workspace_id: actor.workspace_id,
            plan: None,
            concurrency_key: None,
            concurrency_limit: None,
        },
    )
    .await
    .unwrap();
    id
}

async fn saved(db: &DatabaseConnection, id: Uuid) -> yorishiro::models::compute_chunks::Model {
    yorishiro::models::compute_chunks::Entity::find_by_id(id)
        .one(db)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn reindex_chunks_cover_the_entities_in_id_order_and_stay_stable() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let db = &ctx.db;
        let owner = actor(db, &tenant, tenant.owner_id).await;
        let job = parent(db, &owner).await;
        assert_eq!(
            chunks::issue_reindex(db, &owner, job, VERSION, 0, 2)
                .await
                .unwrap(),
            Vec::<Uuid>::new()
        );
        crate::requests::fixtures::rest_create_entity(&request, &tenant).await;
        for _ in 0..4 {
            request
                .post("/api/entities")
                .add_header("Authorization", format!("Bearer {}", tenant.api_key))
                .json(&serde_json::json!({
                    "schema_name": "note", "entity_type": "note", "data": {"title": "more"}
                }))
                .await
                .assert_status(axum::http::StatusCode::CREATED);
        }
        let mut expected: Vec<Uuid> = yorishiro::models::_entities::entity_entities::Entity::find()
            .all(db)
            .await
            .unwrap()
            .into_iter()
            .map(|entity| entity.id)
            .collect();
        expected.sort();
        assert_eq!(expected.len(), 5);

        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 0).await,
            Err(YorishiroError::ValidationFailed { .. })
        ));
        let (first, again) = tokio::join!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2),
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2),
        );
        let ids = first.unwrap();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids, again.unwrap());
        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 6, 2).await,
            Err(YorishiroError::Conflict { .. })
        ));
        let mut covered = Vec::new();
        for &id in &ids {
            covered.extend(
                chunks::chunk_entity_ids(db, &saved(db, id).await)
                    .await
                    .unwrap(),
            );
        }
        assert_eq!(covered, expected);
        request
            .put(&format!("/api/entities/{}", expected[0]))
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&serde_json::json!({"data": {"title": "changed after issuance"}}))
            .await
            .assert_status(axum::http::StatusCode::OK);
        assert!(matches!(
            chunks::chunk_entity_ids(db, &saved(db, ids[0]).await).await,
            Err(YorishiroError::Conflict { .. })
        ));
        assert!(matches!(
            chunks::issue_reindex(db, &owner, job, VERSION, 5, 2).await,
            Err(YorishiroError::Conflict { .. })
        ));
    })
    .await;
}

#[tokio::test]
async fn reindex_fallback_embeds_only_on_the_tenant_worker_and_can_retry() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use axum::http::StatusCode;
    use serde_json::json;

    use yorishiro::services::embedding::{
        EmbeddingProvider, OpenAiCompatibleConfig, OpenAiCompatibleProvider,
    };

    boot_request::<App, _, _>(|request, mut ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let owner = actor(&ctx.db, &tenant, tenant.owner_id).await;
        let auth = format!("Bearer {}", tenant.api_key);
        request.post("/api/schemas").add_header("Authorization", &auth)
            .json(&json!({"name":"note","entity_types":{"note":{"fields":{"title":{"type":"string","x-embed":true}}}}}))
            .await.assert_status(StatusCode::CREATED);
        request.post("/api/entities").add_header("Authorization", &auth)
            .json(&json!({"schema_name":"note","entity_type":"note","data":{"title":"example"}}))
            .await.assert_status(StatusCode::CREATED);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
            "/embeddings", axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let observed = observed.clone();
                async move {
                    assert_eq!(body["input"], json!(["doc: title: example"]));
                    let vector = if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                        json!([1.0])
                    } else {
                        json!([1.0, 0.0])
                    };
                    axum::Json(json!({"data":[{"index":0,"embedding":vector}]}))
                }
            }),
        )).await;
        let provider: Arc<dyn EmbeddingProvider> = Arc::new(OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: server.url.clone(), api_key: "test".into(), model: VERSION.into(),
            dimensions: 2, send_dimensions_param: false, query_instruction: String::new(),
            document_prefix: "doc: ".into(),
        }));
        ctx.shared_store.insert(provider);
        let job = parent(&ctx.db, &owner).await;
        let id = chunks::issue_reindex(&ctx.db, &owner, job, VERSION, 1, 1).await.unwrap()[0];
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        yorishiro::workers::start::configure(
            &mut ctx.config,
            &loco_rs::boot::StartMode::WorkerOnly {
                tags: vec![WorkerTarget::Tenant(tenant.tenant_id).tag()],
            },
        ).unwrap();
        let live = chrono::Utc::now().fixed_offset();
        let node = nodes::register_at(&ctx.db, &owner, VERSION, 1, live).await.unwrap();
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        nodes::stop(&ctx.db, &owner, (&node).into()).await.unwrap();
        assert!(chunks::try_reindex_fallback(&ctx, &owner, id).await.is_err());
        assert!(saved(&ctx.db, id).await.completed_at.is_none());
        assert!(chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert!(!chunks::try_reindex_fallback(&ctx, &owner, id).await.unwrap());
        assert!(chunks::publish_reindex(&ctx, &owner, job).await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }).await;
}
