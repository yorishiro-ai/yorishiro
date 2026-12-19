mod queue;

use crate::requests::fixtures::{TenantArgs, TestTenant};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::requests::boot_request;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use yorishiro::App;
use yorishiro::models::_entities::workspace_workspaces;
use yorishiro::models::entity_embeddings;
use yorishiro::models::{entity_entities, schema_schemas};
use yorishiro::services::embedding::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};

fn note_definition() -> serde_json::Value {
    crate::requests::fixtures::note_schema("note", true)
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn insert_workspace(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
    stamped_model: &str,
) -> uuid::Uuid {
    let TestTenant {
        tenant_id,
        workspace_id,
        ..
    } = TestTenant::create(request, ctx, TenantArgs::default()).await;
    let (previous, _server) = http_provider(stamped_model, usize::MAX).await;
    entity_embeddings::reindex_workspace(&ctx.db, workspace_id, &previous)
        .await
        .expect("stamp the previous deployed model");
    let def = serde_json::from_value(note_definition()).expect("parse definition");
    schema_schemas::create_schema(
        &ctx.db,
        tenant_id,
        workspace_id,
        def,
        schema_schemas::SchemaOrigin::Inherit,
    )
    .await
    .expect("create schema");
    workspace_id
}

async fn insert_entity(
    ctx: &loco_rs::app::AppContext,
    workspace_id: uuid::Uuid,
    title: &str,
) -> entity_entities::EntityRecord {
    entity_entities::create(
        &ctx.db,
        workspace_id,
        entity_entities::CreateEntityInput {
            provenance: None,
            entity_type: "note".into(),
            data: serde_json::json!({ "title": title }),
        },
        None,
    )
    .await
    .expect("create entity")
}

async fn stamped_model(ctx: &loco_rs::app::AppContext, workspace_id: uuid::Uuid) -> Option<String> {
    workspace_workspaces::Entity::find_by_id(workspace_id)
        .select_only()
        .column(workspace_workspaces::Column::EmbeddingModel)
        .into_tuple::<Option<String>>()
        .one(&ctx.db)
        .await
        .expect("query stamp")
        .flatten()
}

async fn embedding_is_set(ctx: &loco_rs::app::AppContext, entity_id: uuid::Uuid) -> bool {
    entity_embeddings::Entity::find()
        .filter(yorishiro::models::_entities::entity_embeddings::Column::EntityId.eq(entity_id))
        .select_only()
        .column_as(
            yorishiro::models::_entities::entity_embeddings::Column::Embedding.is_not_null(),
            "has_embedding",
        )
        .into_tuple::<bool>()
        .one(&ctx.db)
        .await
        .expect("query embedding")
        .unwrap_or(false)
}

async fn http_provider(
    model: &str,
    succeeds_before_failing: usize,
) -> (OpenAiCompatibleProvider, crate::http_stub::HttpStub) {
    let calls = Arc::new(AtomicUsize::new(0));
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let calls = calls.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) >= succeeds_before_failing {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                let data = body["input"]
                    .as_array()
                    .expect("embedding inputs")
                    .iter()
                    .enumerate()
                    .map(|(index, _)| serde_json::json!({"index": index, "embedding": vec![0.5_f32; 768]}))
                    .collect::<Vec<_>>();
                Ok(axum::Json(serde_json::json!({"data": data})))
            }
        }),
    ))
    .await;
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
        base_url: server.url.clone(),
        api_key: "test-key".into(),
        model: model.into(),
        dimensions: 768,
        send_dimensions_param: false,
        query_instruction: String::new(),
        document_prefix: String::new(),
    });
    (provider, server)
}

/// An entity modified between `reindex_workspace`'s batch fetch and its write landing must be reported as a failure, not silently counted as reindexed, or the workspace would restamp while that row still holds a vector from before the concurrent modification: the exact stamp/data mismatch the write-time model check exists to catch, this time caused by the migration tool racing an ordinary write instead of a misconfigured deployment.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
async fn seed_two_entities(
    request: &loco_rs::TestServer,
    ctx: &loco_rs::app::AppContext,
) -> (uuid::Uuid, entity_entities::EntityRecord) {
    let workspace_id = insert_workspace(request, ctx, "nomic-ai/nomic-embed-text-v1.5").await;
    let first = insert_entity(ctx, workspace_id, "first entity").await;
    insert_entity(ctx, workspace_id, "second entity").await;
    (workspace_id, first)
}

/// An OpenAI-compatible stub whose first embedding call parks until the test releases it, so the test can change the workspace while a run is in flight.
struct GatedProvider {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Semaphore>,
    provider: OpenAiCompatibleProvider,
    _server: crate::http_stub::HttpStub,
}

async fn gated_provider(model: &str) -> GatedProvider {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let (started, gate) = (entered.clone(), release.clone());
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let (started, gate, calls) = (started.clone(), gate.clone(), calls.clone());
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    started.notify_one();
                    gate.acquire().await.unwrap().forget();
                }
                let data = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, _)| serde_json::json!({"index": index, "embedding": vec![0.5_f32; 768]}))
                    .collect::<Vec<_>>();
                axum::Json(serde_json::json!({"data": data}))
            }
        }),
    ))
    .await;
    let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
        base_url: server.url.clone(),
        api_key: "test-key".into(),
        model: model.into(),
        dimensions: 768,
        send_dimensions_param: false,
        query_instruction: String::new(),
        document_prefix: String::new(),
    });
    GatedProvider {
        entered,
        release,
        provider,
        _server: server,
    }
}

/// Runs `reindex` and `modify` together and requires the run to be rejected because the workspace changed underneath it.
async fn rejected_by_concurrent_change<T, E: std::fmt::Display>(
    reindex: impl Future<Output = Result<T, E>>,
    modify: impl Future<Output = ()>,
) {
    let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(reindex, modify)
    })
    .await
    .expect("concurrent reindex completes");
    let Err(error) = outcome else {
        panic!("concurrent mutation must reject atomic publication");
    };
    assert!(error.to_string().contains("changed"), "{error}");
}

/// A newer reindex supersedes a paused run on both backends without mixing vectors.
#[tokio::test]
async fn newer_reindex_supersedes_a_paused_run() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let (workspace_id, first) = seed_two_entities(&request, &ctx).await;

        let gated = gated_provider("intfloat/multilingual-e5-base").await;
        let (entered, release, provider) = (&gated.entered, &gated.release, &gated.provider);
        let reindex = entity_embeddings::reindex_workspace(&ctx.db, workspace_id, provider);
        let modify = async {
            entered.notified().await;
            let (latest, _server) = http_provider("latest-model", usize::MAX).await;
            let result = entity_embeddings::reindex_workspace(&ctx.db, workspace_id, &latest)
                .await
                .unwrap();
            assert!(result.failures.is_empty());
            release.add_permits(1);
        };
        Box::pin(rejected_by_concurrent_change(reindex, modify)).await;
        assert!(embedding_is_set(&ctx, first.id).await);

        assert_eq!(
            stamped_model(&ctx, workspace_id).await,
            Some("latest-model".into()),
            "a superseded run must not overwrite the latest stamp"
        );
    })
    .await;
}

/// A task is attributed by the workspace it was given, so its trail row names where it ran.
#[tokio::test]
async fn a_workspace_task_row_names_its_workspace_and_tenant() {
    use loco_rs::app::Hooks;
    use loco_rs::task::{Tasks, Vars};
    use yorishiro::App;
    use yorishiro::models::_entities::api_events;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut tasks = Tasks::default();
        App::register_tasks(&mut tasks);
        // A conflicting tenant_id must not override the tenant that owns the workspace.
        for tenant_id in [None, Some(uuid::Uuid::new_v4())] {
            let mut args = vec![format!("workspace_id:{}", tenant.workspace_id)];
            if let Some(tenant_id) = tenant_id {
                args.push(format!("tenant_id:{tenant_id}"));
            }
            tasks
                .run(&ctx, "resync_embeddings", &Vars::from_args(args))
                .await
                .unwrap();
        }
        let rows = api_events::Entity::find()
            .filter(api_events::Column::Transport.eq("task"))
            .filter(api_events::Column::EventName.eq("resync_embeddings"))
            .all(&ctx.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.tenant_id, Some(tenant.tenant_id));
            assert_eq!(row.workspace_id, Some(tenant.workspace_id));
        }
    })
    .await;
}
