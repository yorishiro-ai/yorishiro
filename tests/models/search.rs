use crate::requests::boot_request;
use aws_lc_rs::digest::{SHA256, digest};
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, IntoActiveModel};
use sea_orm::{EntityTrait, Statement};
use yorishiro::App;
use yorishiro::models::_entities::{
    entity_embeddings as vectors, entity_entities as entities, workspace_workspaces,
};
use yorishiro::models::entity_embeddings;
use yorishiro::models::{schema_schemas, search};

fn note_definition() -> serde_json::Value {
    crate::requests::fixtures::note_schema("note", true)
}

#[tokio::test]
async fn postgres_candidate_recall_1024() {
    postgres_genuine_recall(
        1024,
        include_str!("../fixtures/search/recall_1024.json"),
        include_bytes!("../fixtures/search/recall_1024.f32"),
    )
    .await;
}

#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
#[expect(
    clippy::too_many_lines,
    reason = "corpus integrity, graph construction, exact baseline, and approximate recall share the same indexed vectors"
)]
async fn postgres_genuine_recall(dimensions: usize, metadata: &str, bytes: &[u8]) {
    if !crate::require_postgres_backend() {
        return;
    }

    let metadata: serde_json::Value = serde_json::from_str(metadata).unwrap();
    assert_eq!(
        hex::encode(digest(&SHA256, bytes).as_ref()),
        metadata["sha256"].as_str().unwrap()
    );
    assert_eq!(bytes.len(), (2100 + 12) * dimensions * 4);
    let corpus: Vec<Vec<f32>> = bytes
        .chunks_exact(dimensions * 4)
        .map(|row| {
            row.as_chunks::<4>()
                .0
                .iter()
                .map(|value| f32::from_le_bytes(*value))
                .collect()
        })
        .collect();
    assert!(corpus.iter().flatten().all(|value| value.is_finite()));
    boot_request::<App, _, _>(|request, ctx| async move {
        let fixture =
            crate::requests::fixtures::TestTenant::create(&request, &ctx, crate::requests::fixtures::TenantArgs::default()).await;
        schema_schemas::create_schema(
            &ctx.db,
            fixture.tenant_id,
            fixture.workspace_id,
            serde_json::from_value(note_definition()).unwrap(),
            schema_schemas::SchemaOrigin::Inherit,
        )
        .await
        .unwrap();
        let seed = crate::requests::fixtures::insert_entity(&ctx.db, fixture.workspace_id, "note", serde_json::json!({"title":"corpus seed"}))
        .await
        .unwrap();
        let original = entities::Entity::find_by_id(seed.id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap();
        let ids: Vec<_> = (0..2100).map(|_| uuid::Uuid::now_v7()).collect();
        entities::Entity::insert_many(ids.iter().enumerate().map(|(i, id)| {
            let mut row = original.clone().into_active_model();
            row.id = Set(*id);
            row.data = Set(serde_json::json!({"title": metadata["documents"][i]}));
            row
        }))
        .exec(&ctx.db)
        .await
        .unwrap();
        for (id_batch, vector_batch) in ids.chunks(100).zip(corpus[..2100].chunks(100)) {
            vectors::Entity::insert_many(id_batch.iter().zip(vector_batch).map(|(id, vector)| {
                vectors::ActiveModel {
                    workspace_id: Set(fixture.workspace_id),
                    entity_id: Set(*id),
                    tenant_id: Set(fixture.tenant_id),
                    embedding: Set(Some(sea_orm::entity::prelude::PgVector::from(
                        vector.clone(),
                    ))),
                }
            }))
            .exec(&ctx.db)
            .await
            .unwrap();
        }
        let mut workspace = workspace_workspaces::Entity::find_by_id(fixture.workspace_id)
            .one(&ctx.db)
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        workspace.embedding_dimensions = Set(Some(i32::try_from(dimensions).unwrap()));
        workspace.embedding_model = Set(Some(metadata["model"].as_str().unwrap().into()));
        workspace.update(&ctx.db).await.unwrap();
        let index = format!("ysr_hnsw_{}_d{dimensions}", fixture.workspace_id.simple());
        let build = 0;
            entity_embeddings::maintain_workspace_indexes(&ctx.db)
                .await
                .unwrap();
            ctx.db
                .execute_unprepared("ANALYZE entity_entities; ANALYZE entity_embeddings")
                .await
                .unwrap();
            let txn = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id)
                .await
                .unwrap();
            for (i, vector) in corpus[2100..].iter().enumerate() {
                let query = search::SearchQuery {
                    limit: 10,
                    ..Default::default()
                };
                let statement = ctx.db.get_database_backend().build(
                    &search::vector_candidates_query(
                        sea_orm::DatabaseBackend::Postgres,
                        fixture.workspace_id,
                        vector.clone(),
                        &query,
                    )
                    .unwrap(),
                );
                if dimensions <= 2000 {
                assert!(
                    statement.to_string().contains("LIMIT 1000")
                );
                txn.execute_unprepared(
                    "SET LOCAL hnsw.ef_search=400; SET LOCAL hnsw.iterative_scan=relaxed_order",
                )
                .await
                .unwrap();
                let mut explain = statement.clone();
                explain.sql = format!("EXPLAIN (ANALYZE, FORMAT JSON) {}", explain.sql);
                let plan = txn
                    .query_one_raw(explain)
                    .await
                    .unwrap()
                    .unwrap()
                    .try_get::<serde_json::Value>("", "QUERY PLAN")
                    .unwrap();
                let mut nodes = vec![&plan[0]["Plan"]];
                let mut hnsw_used = false;
                while let Some(node) = nodes.pop() {
                    if node["Index Name"].as_str() == Some(&index) {
                        assert!(node["Actual Loops"].as_f64().unwrap() > 0.0);
                        hnsw_used = true;
                    }
                    if let Some(children) = node["Plans"].as_array() {
                        nodes.extend(children);
                    }
                }
                assert!(hnsw_used, "{plan}");
                assert_eq!(plan[0]["Plan"]["Node Type"], "Limit", "{plan}");
                assert!(plan[0]["Plan"]["Actual Rows"].as_f64().unwrap() <= 1000.0, "{plan}");
                } else {
                    let state = txn.query_one_raw(Statement::from_sql_and_values(
                        sea_orm::DatabaseBackend::Postgres,
                        "SELECT indisvalid FROM pg_index WHERE indexrelid=to_regclass($1)",
                        [index.clone().into()],
                    )).await.unwrap().unwrap();
                    assert!(state.try_get::<bool>("", "indisvalid").unwrap(), "the high-dimensional halfvec HNSW index must be valid before the recall run");
                }
                let hits =
                    search::search_by_vector(&txn, fixture.workspace_id, vector.clone(), query)
                        .await
                        .unwrap();
                txn.execute_unprepared(
                    "SET LOCAL enable_indexscan=off; SET LOCAL enable_bitmapscan=off",
                )
                .await
                .unwrap();
                let exact_statement = ctx.db.get_database_backend().build(
                    &search::vector_candidates_query(
                        sea_orm::DatabaseBackend::Postgres,
                        fixture.workspace_id,
                        vector.clone(),
                        &search::SearchQuery {
                            limit: 10,
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                );
                let exact: Vec<uuid::Uuid> = txn
                    .query_all_raw(exact_statement)
                    .await
                    .unwrap()
                    .iter()
                    .take(10)
                    .map(|row| row.try_get("", "id").unwrap())
                    .collect();
                txn.execute_unprepared(
                    "SET LOCAL enable_indexscan=on; SET LOCAL enable_bitmapscan=on",
                )
                .await
                .unwrap();
                assert_eq!(hits.len(), 10);
                assert_eq!(hits[0].entity.id, exact[0], "build={build}, query={i}");
                assert!(
                    hits.iter().all(|hit| exact.contains(&hit.entity.id)),
                    "recall@10 must be 1: build={build}, query={i}"
                );
            }
            println!("genuine dimensions={dimensions} build={build}: 12/12 queries recall@10=1 and exact top1; HNSW candidates <=1000");
            txn.rollback().await.unwrap();

    })
    .await;
}
