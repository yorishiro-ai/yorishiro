#[tokio::test]
async fn rejects_a_missing_queue_before_dispatch() {
    use uuid::Uuid;
    use yorishiro::workers::reindex::enqueue_reindex;

    crate::requests::boot_request::<yorishiro::App, _, _>(|_request, mut ctx| async move {
        ctx.queue_provider = None;
        let error = enqueue_reindex(&ctx, Uuid::now_v7(), None)
            .await
            .expect_err("missing queue must fail");
        assert_eq!(error.to_string(), "no queue provider configured");
    })
    .await;
}
#[tokio::test]
async fn reindex_accepts_more_entities_than_sql_can_bind() {
    use sea_orm::{ActiveValue::Set, EntityTrait};
    use serde_json::json;
    use uuid::Uuid;
    use yorishiro::models::{entity_embeddings, entity_entities, schema_schemas};
    use yorishiro::services::embedding::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};

    use crate::requests::fixtures::{TenantArgs, TestTenant};

    const TOTAL: usize = 65_536;
    const BATCH_SIZE: usize = 512;

    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let fixture = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let (schema, _) = schema_schemas::create_schema(
            &ctx.db,
            fixture.tenant_id,
            fixture.workspace_id,
            serde_json::from_value(json!({
                "name": "note", "entity_types": {"note": {"fields": {"title": {"type": "string"}}}}
            }))
            .unwrap(),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let now = chrono::Utc::now().fixed_offset();
        // Seed in small batches so only the reindex query can hit the bind limit.
        for _ in 0..TOTAL / BATCH_SIZE {
            let rows = (0..BATCH_SIZE).map(|_| entity_entities::ActiveModel {
                id: Set(Uuid::now_v7()),
                workspace_id: Set(fixture.workspace_id),
                schema_id: Set(schema.id),
                schema_version: Set(schema.version),
                entity_type: Set("note".into()),
                data: Set(json!({"title": "not embedded"})),
                embedding_sync_token: Set("test".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            });
            entity_entities::Entity::insert_many(rows)
                .exec_without_returning(&ctx.db)
                .await
                .unwrap();
        }
        let provider = OpenAiCompatibleProvider::new(OpenAiCompatibleConfig {
            base_url: "http://unused.invalid".into(),
            api_key: "test".into(),
            model: "reindex-bind-limit".into(),
            dimensions: 3,
            send_dimensions_param: false,
            query_instruction: String::new(),
            document_prefix: String::new(),
        });
        let result = entity_embeddings::reindex_workspace(&ctx.db, fixture.workspace_id, &provider)
            .await
            .unwrap();
        assert!(result.failures.is_empty());
        assert_eq!(result.total, TOTAL);
        assert_eq!(result.reindexed, TOTAL);
    })
    .await;
}
