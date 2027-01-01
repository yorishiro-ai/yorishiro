use crate::requests::boot_request;
use crate::requests::fixtures::{TenantArgs, TestTenant};
#[cfg(feature = "enterprise")]
use sea_orm::ActiveValue::Set;
use sea_orm::QuerySelect;
#[cfg(feature = "enterprise")]
use sea_orm::sqlx::Connection as _;
#[cfg(feature = "enterprise")]
use sea_orm::{ActiveModelTrait, ConnectionTrait, IntoActiveModel, Statement, TransactionTrait};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use yorishiro::App;
use yorishiro::models::_entities::workspace_workspaces;
#[cfg(feature = "enterprise")]
use yorishiro::models::_entities::{entity_embeddings as vectors, entity_entities as entities};
use yorishiro::models::entity_entities;
#[cfg(feature = "enterprise")]
use yorishiro::models::search;
use yorishiro::models::{entity_embeddings, schema_schemas};
use yorishiro::services::embedding::OpenAiCompatibleProvider;

#[cfg(feature = "enterprise")]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the same partition and workspace track maintenance locks, promotion, metadata changes, failure recovery, and graph retirement"
)]
async fn postgres_workspace_hnsw_promotion_and_cleanup() {
    if !crate::require_postgres_backend() {
        return;
    }
    boot_request::<App, _, _>(|request, ctx| async move {
        let fixture = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        schema_schemas::create_schema(&ctx.db, fixture.tenant_id, fixture.workspace_id,
            serde_json::from_value(note_definition()).unwrap(), schema_schemas::SchemaOrigin::Inherit).await.unwrap();
        let entity = crate::requests::fixtures::insert_entity(&ctx.db, fixture.workspace_id, "note", serde_json::json!({"title":"index fixture"})).await.unwrap();
        let original = entities::Entity::find_by_id(entity.id).one(&ctx.db).await.unwrap().unwrap();
        let ids: Vec<_> = (0..2000).map(|_| uuid::Uuid::now_v7()).collect();
        let rows = ids.iter().map(|id| { let mut row = original.clone().into_active_model(); row.id=Set(*id); row });
        entities::Entity::insert_many(rows).exec(&ctx.db).await.unwrap();
        let rows = ids.iter().enumerate().map(|(i, id)| vectors::ActiveModel {
            workspace_id:Set(fixture.workspace_id), entity_id:Set(*id), tenant_id:Set(fixture.tenant_id),
            embedding:Set(Some(sea_orm::entity::prelude::PgVector::from((0..7).map(|axis| {
                #[expect(clippy::cast_precision_loss, reason = "the remainder is below 104729 and exactly representable as f32")]
                let coordinate = ((i + 1) * (axis + 11) * 7919 % 104_729) as f32;
                coordinate / 104_729.0 + 0.01
            }).collect::<Vec<_>>())))
        });
        vectors::Entity::insert_many(rows).exec(&ctx.db).await.unwrap();
        let mut workspace = workspace_workspaces::Entity::find_by_id(fixture.workspace_id).one(&ctx.db).await.unwrap().unwrap().into_active_model();
        workspace.embedding_dimensions=Set(Some(7)); workspace.embedding_model=Set(Some("fixture".into()));
        workspace.update(&ctx.db).await.unwrap();
        let index = format!("ysr_hnsw_{}_d7", fixture.workspace_id.simple());
        // A second maintainer must skip while the real session lock is held.
        let mut lock = ctx.db.get_postgres_connection_pool().acquire().await.unwrap().detach();
        sea_orm::sqlx::query("SELECT pg_advisory_lock(hashtextextended('embedding-index-maintenance',0))")
            .execute(&mut lock).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), entity_embeddings::maintain_workspace_indexes(&ctx.db)).await.unwrap().unwrap();
        let present: Option<String> = sea_orm::sqlx::query_scalar("SELECT to_regclass($1)::text").bind(&index).fetch_one(&mut lock).await.unwrap();
        assert!(present.is_none(), "a competing maintenance session must not create the index");
        // Wait for PostgreSQL to confirm the unlock before asking another session to take it.
        let released: bool = sea_orm::sqlx::query_scalar("SELECT pg_advisory_unlock(hashtextextended('embedding-index-maintenance',0))")
            .fetch_one(&mut lock).await.unwrap();
        assert!(released, "the competing session must still hold the maintenance lock");
        lock.close().await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        let exists = |name: String| ConnectionTrait::query_one_raw(&ctx.db, Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres, "SELECT indisvalid FROM pg_index WHERE indexrelid=to_regclass($1)", [name.into()]));
        assert!(exists(index.clone()).await.unwrap().expect("maintenance must create the workspace index").try_get::<bool>("","indisvalid").unwrap());
        let txn = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id).await.unwrap();
        let role = txn.query_one_raw(Statement::from_string(sea_orm::DatabaseBackend::Postgres,
            "SELECT current_user AS role, rolsuper FROM pg_roles WHERE rolname=current_user")).await.unwrap().unwrap();
        assert_eq!(role.try_get::<String>("", "role").unwrap(), "yorishiro_app");
        assert!(!role.try_get::<bool>("", "rolsuper").unwrap());
        txn.execute_unprepared("SET LOCAL plan_cache_mode=force_custom_plan; SET LOCAL hnsw.ef_search=200; SET LOCAL hnsw.iterative_scan=relaxed_order").await.unwrap();
        let query = search::SearchQuery { limit: 200, ..Default::default() };
        let vector = vec![1.0_f32;7];
        let statement = ctx.db.get_database_backend().build(&search::vector_candidates_query(
            sea_orm::DatabaseBackend::Postgres, fixture.workspace_id, vector.clone(), &query).unwrap());
        let mut explain = statement.clone();
        explain.sql = format!("EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON) {}", explain.sql);
        let plan = txn.query_one_raw(explain).await.unwrap().unwrap().try_get::<serde_json::Value>("", "QUERY PLAN").unwrap();
        println!("production vector plan: {plan}");
        assert!(plan.to_string().contains(&index), "production query must use workspace HNSW: {plan}");
        let natural = txn.query_all_raw(statement.clone()).await.unwrap();
        assert!(natural.len() > 40, "candidate limit must not be capped at pgvector's default 40");
        txn.execute_unprepared("SET LOCAL hnsw.ef_search=40; SET LOCAL hnsw.iterative_scan=off").await.unwrap();
        let hits = search::search_by_vector(&txn, fixture.workspace_id, vector, query).await.unwrap();
        assert_eq!(hits.len(), 200);
        let settings = txn.query_one_raw(Statement::from_string(sea_orm::DatabaseBackend::Postgres,
            "SELECT current_setting('hnsw.ef_search') AS ef, current_setting('hnsw.iterative_scan') AS scan")).await.unwrap().unwrap();
        assert_eq!(settings.try_get::<String>("", "ef").unwrap(), "40");
        assert_eq!(settings.try_get::<String>("", "scan").unwrap(), "off");
        txn.execute_unprepared("SET LOCAL enable_indexscan=off; SET LOCAL enable_bitmapscan=off").await.unwrap();
        let exact = txn.query_all_raw(statement).await.unwrap();
        assert!(exact.len() >= 200);
        let exact_ids: std::collections::HashSet<uuid::Uuid> = exact.iter().take(200).map(|row| row.try_get("", "id").unwrap()).collect();
        let recall = f64::from(u32::try_from(hits.iter().filter(|hit| exact_ids.contains(&hit.entity.id)).count()).unwrap()) / 200.0;
        assert!(recall >= 0.95, "production recall@200={recall}; plan={plan}");
        txn.rollback().await.unwrap();
        // Hold the actual partition lock until concurrent index construction is waiting.
        let partition = ctx.db.query_one_raw(Statement::from_string(sea_orm::DatabaseBackend::Postgres,
            format!("SELECT tableoid::regclass::text AS name FROM entity_embeddings WHERE workspace_id='{}' LIMIT 1", fixture.workspace_id)))
            .await.unwrap().unwrap().try_get::<String>("", "name").unwrap();
        let remainder: i32 = partition.strip_prefix("entity_embeddings_p").unwrap().parse().unwrap();
        let neighbor = ctx.db.query_one_raw(Statement::from_sql_and_values(sea_orm::DatabaseBackend::Postgres,
            "SELECT id FROM (SELECT uuidv7() AS id FROM generate_series(1,4096)) candidates WHERE satisfies_hash_partition('entity_embeddings'::regclass,64,$1,id) LIMIT 1",
            [remainder.into()])).await.unwrap().unwrap().try_get::<uuid::Uuid>("", "id").unwrap();
        let mut neighbor_workspace = workspace_workspaces::Entity::find_by_id(fixture.workspace_id)
            .one(&ctx.db).await.unwrap().unwrap().into_active_model();
        neighbor_workspace.id = Set(neighbor);
        let neighbor_name = format!("workspace-{}", neighbor.simple());
        neighbor_workspace.name = Set(neighbor_name.clone());
        neighbor_workspace.name_key = Set(neighbor_name);
        neighbor_workspace.insert(&ctx.db).await.unwrap();
        // Direct write (a): the copied entities need a schema version inside the copied workspace.
        let neighbor_body = uuid::Uuid::now_v7();
        yorishiro::models::_entities::schema_bodies::ActiveModel {
            id: Set(neighbor_body), workspace_id: Set(neighbor), tenant_id: Set(fixture.tenant_id),
            name: Set("neighbor-schema".into()), name_key: Set("neighbor-schema".into()),
            last_issued_version: Set(original.schema_version), ..Default::default()
        }.insert(&ctx.db).await.unwrap();
        let mut neighbor_schema = schema_schemas::Entity::find()
            .filter(yorishiro::models::_entities::schema_schemas::Column::SchemaBodyId.eq(original.schema_id))
            .filter(yorishiro::models::_entities::schema_schemas::Column::Version.eq(original.schema_version))
            .one(&ctx.db).await.unwrap().unwrap().into_active_model();
        neighbor_schema.id = Set(uuid::Uuid::now_v7());
        neighbor_schema.workspace_id = Set(neighbor);
        neighbor_schema.schema_body_id = Set(neighbor_body);
        neighbor_schema.insert(&ctx.db).await.unwrap();
        let neighbor_ids: Vec<_> = (0..3000).map(|_| uuid::Uuid::now_v7()).collect();
        entities::Entity::insert_many(neighbor_ids.iter().map(|id| {
            let mut row = original.clone().into_active_model(); row.id=Set(*id); row.workspace_id=Set(neighbor); row.schema_id=Set(neighbor_body); row
        })).exec(&ctx.db).await.unwrap();
        vectors::Entity::insert_many(neighbor_ids.iter().map(|id| vectors::ActiveModel {
            workspace_id:Set(neighbor), entity_id:Set(*id), tenant_id:Set(fixture.tenant_id),
            embedding:Set(Some(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;7])))
        })).exec(&ctx.db).await.unwrap();
        let same_partition = ctx.db.query_one_raw(Statement::from_sql_and_values(sea_orm::DatabaseBackend::Postgres,
            "SELECT tableoid::regclass::text AS name FROM entity_embeddings WHERE workspace_id=$1 LIMIT 1", [neighbor.into()]))
            .await.unwrap().unwrap().try_get::<String>("", "name").unwrap();
        assert_eq!(same_partition, partition);
        let scoped = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id).await.unwrap();
        let after = search::search_by_vector(&scoped, fixture.workspace_id, vec![1.0_f32;7], search::SearchQuery { limit:200, ..Default::default() }).await.unwrap();
        assert!(after.iter().all(|hit| hit.entity.workspace_id == fixture.workspace_id));
        let after_ids: std::collections::HashSet<_> = after.iter().map(|hit| hit.entity.id).collect();
        assert_eq!(after_ids, hits.iter().map(|hit| hit.entity.id).collect(), "neighbor vectors must not change the workspace graph results");
        let after_recall = f64::from(u32::try_from(after_ids.intersection(&exact_ids).count()).unwrap()) / 200.0;
        assert_eq!(after_recall, recall);
        scoped.rollback().await.unwrap();
        workspace_workspaces::Entity::delete_by_id(neighbor).exec(&ctx.db).await.unwrap();
        ctx.db.execute_unprepared(&format!("DROP INDEX CONCURRENTLY \"{index}\"")).await.unwrap();
        let blocker = ctx.db.begin().await.unwrap();
        blocker.execute_unprepared(&format!("LOCK TABLE {partition} IN SHARE MODE")).await.unwrap();
        let maintenance_db = ctx.db.clone();
        let maintenance = tokio::spawn(async move { entity_embeddings::maintain_workspace_indexes(&maintenance_db).await });
        crate::requests::jobs::wait_until("maintenance to reach the actual concurrent build lock", std::time::Duration::from_secs(15), || async {
            let waiting = ctx.db.query_one_raw(Statement::from_sql_and_values(sea_orm::DatabaseBackend::Postgres,
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event_type='Lock' AND query LIKE $1) AS waiting",
                [format!("CREATE INDEX CONCURRENTLY \"{index}\"%").into()])).await.unwrap().unwrap().try_get::<bool>("", "waiting").unwrap();
            waiting.then_some(())
        }).await;
        let (provider, _server) = fixed_width_provider(7).await;
        let reindex_db = ctx.db.clone();
        let workspace_id = fixture.workspace_id;
        let publication = tokio::spawn(async move { entity_embeddings::reindex_workspace(&reindex_db, workspace_id, &provider).await });
        crate::requests::jobs::wait_until("real reindex to fence publication while index build is blocked", std::time::Duration::from_secs(15), || async {
            let workspace = workspace_workspaces::Entity::find_by_id(fixture.workspace_id).one(&ctx.db).await.unwrap().unwrap();
            workspace.embedding_reindexing.then_some(())
        }).await;
        blocker.rollback().await.unwrap();
        maintenance.await.unwrap().unwrap();
        let published = publication.await.unwrap().unwrap();
        assert!(published.failures.is_empty());
        assert_eq!(published.reindexed, 2001);
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(index.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap());
        let stamped = workspace_workspaces::Entity::find_by_id(fixture.workspace_id).one(&ctx.db).await.unwrap().unwrap();
        assert_eq!(stamped.embedding_dimensions, Some(7));
        assert!(!stamped.embedding_reindexing);
        let spread = |i: usize| (0..4000_usize).map(|axis| {
            #[expect(clippy::cast_precision_loss, reason = "the remainder is below 104729 and exactly representable as f32")]
            let coordinate = ((i + 1) * (axis + 11) * 7919 % 104_729) as f32;
            coordinate / 104_729.0 - 0.5
        }).collect::<Vec<f32>>();
        vectors::Entity::delete_many().filter(vectors::Column::WorkspaceId.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        vectors::Entity::insert_many(ids.iter().enumerate().map(|(i, id)| vectors::ActiveModel {
            workspace_id:Set(fixture.workspace_id), entity_id:Set(*id), tenant_id:Set(fixture.tenant_id),
            embedding:Set(Some(sea_orm::entity::prelude::PgVector::from(spread(i))))
        })).exec(&ctx.db).await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingDimensions,
            sea_orm::sea_query::Expr::value(4000)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        let high_index = format!("ysr_hnsw_{}_d4000", fixture.workspace_id.simple());
        let abandoned = format!("ysr_hnsw_{}_d4000_nl2", fixture.workspace_id.simple());
        let partition = ctx.db.query_one_raw(Statement::from_string(sea_orm::DatabaseBackend::Postgres,
            format!("SELECT tableoid::regclass::text AS name FROM entity_embeddings WHERE workspace_id='{}' LIMIT 1", fixture.workspace_id)))
            .await.unwrap().unwrap().try_get::<String>("", "name").unwrap();
        ctx.db.execute_unprepared(&format!("CREATE INDEX \"{abandoned}\" ON {partition}(workspace_id)")).await.unwrap();
        let by_hand = "ysr_hnsw_by_hand";
        ctx.db.execute_unprepared(&format!("CREATE INDEX {by_hand} ON {partition}(tenant_id)")).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(abandoned.clone()).await.unwrap().is_none());
        assert!(exists(by_hand.into()).await.unwrap().is_some(), "an index this maintenance did not name survives");
        assert!(exists(high_index.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap(), "the width change must build the halfvec index");
        assert!(exists(index.clone()).await.unwrap().is_none(), "the old width's index must be retired");
        let tenant = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id).await.unwrap();
        let positive = search::search_by_vector(&tenant, fixture.workspace_id, spread(0), search::SearchQuery { limit:10, ..Default::default() }).await.unwrap();
        assert_eq!(positive.len(), 10);
        assert_eq!(positive[0].entity.id, ids[0], "the stored vector itself must rank first");
        assert!(positive[0].distance.unwrap().abs() < 0.00001);
        let mut nearest = vec![0.001_f32;4000]; nearest[0] = 1.0;
        tenant.rollback().await.unwrap();
        vectors::Entity::update_many().col_expr(vectors::Column::Embedding,
            sea_orm::sea_query::Expr::val(sea_orm::entity::prelude::PgVector::from(nearest)))
            .filter(vectors::Column::EntityId.eq(ids[1])).exec(&ctx.db).await.unwrap();
        let tenant = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id).await.unwrap();
        let mut signed = vec![0.0_f32;4000]; signed[0] = 1.0;
        let reranked = search::search_by_vector(&tenant, fixture.workspace_id, signed.clone(), search::SearchQuery { limit:10, ..Default::default() }).await.unwrap();
        assert_eq!(reranked.len(), 10);
        assert_eq!(reranked[0].entity.id, ids[1], "high-dimensional HNSW must retain the closest original cosine");
        assert!(reranked.iter().all(|hit| hit.entity.workspace_id == fixture.workspace_id));
        assert!(reranked.windows(2).all(|pair| pair[0].distance <= pair[1].distance));
        tenant.rollback().await.unwrap();
        let deleted_id = ids[1];
        vectors::Entity::delete_many().filter(vectors::Column::EntityId.eq(deleted_id)).exec(&ctx.db).await.unwrap();
        let after_delete = search::search_by_vector(&ctx.db, fixture.workspace_id, signed, search::SearchQuery { limit:10, ..Default::default() }).await.unwrap();
        assert_eq!(after_delete.len(), 10);
        assert!(after_delete.iter().all(|hit| hit.entity.id != deleted_id));
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(high_index.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap(), "a workspace below the threshold keeps its index");
        vectors::ActiveModel {
            workspace_id: Set(fixture.workspace_id), entity_id: Set(deleted_id), tenant_id: Set(fixture.tenant_id),
            embedding: Set(Some(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;4000]))),
        }.insert(&ctx.db).await.unwrap();
        vectors::Entity::update_many().col_expr(vectors::Column::Embedding,
            sea_orm::sea_query::Expr::val(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;4096])))
            .filter(vectors::Column::WorkspaceId.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingDimensions,
            sea_orm::sea_query::Expr::value(4096)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        let top_index = format!("ysr_hnsw_{}_d4096", fixture.workspace_id.simple());
        assert!(exists(high_index.clone()).await.unwrap().is_none(), "the superseded halfvec index must be retired");
        assert!(exists(top_index.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap(), "the 4096 width must build the truncated halfvec index");
        let tenant = yorishiro::db::begin_workspace(&ctx, fixture.tenant_id, fixture.workspace_id).await.unwrap();
        let hits = search::search_by_vector(&tenant, fixture.workspace_id, vec![1.0;4096], search::SearchQuery { limit:10, ..Default::default() }).await.unwrap();
        assert_eq!(hits.len(), 10);
        assert!(hits.iter().all(|hit| hit.distance.unwrap().abs() < 0.00001));
        tenant.rollback().await.unwrap();
        vectors::Entity::update_many().col_expr(vectors::Column::Embedding,
            sea_orm::sea_query::Expr::val(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;7])))
            .filter(vectors::Column::WorkspaceId.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingDimensions,
            sea_orm::sea_query::Expr::value(7)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(high_index).await.unwrap().is_none());
        assert!(exists(top_index).await.unwrap().is_none(), "the 4096 index must be retired on shrinkage");
        assert!(exists(index.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap(), "the shrunken width rebuilds the full-precision index");
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingReindexing,
            sea_orm::sea_query::Expr::value(true)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        let publication = ctx.db.begin().await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingDimensions,
            sea_orm::sea_query::Expr::value(13)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&publication).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), entity_embeddings::maintain_workspace_indexes(&ctx.db)).await.unwrap().unwrap();
        assert!(exists(index.clone()).await.unwrap().is_some());
        publication.rollback().await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingReindexing,
            sea_orm::sea_query::Expr::value(false)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        vectors::Entity::delete_many().filter(vectors::Column::EntityId.eq(ids[0])).exec(&ctx.db).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(index.clone()).await.unwrap().is_some());
        vectors::Entity::update_many().col_expr(vectors::Column::Embedding,
            sea_orm::sea_query::Expr::val(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;13])))
            .filter(vectors::Column::WorkspaceId.eq(fixture.workspace_id))
            .exec(&ctx.db).await.unwrap();
        workspace_workspaces::Entity::update_many().col_expr(workspace_workspaces::Column::EmbeddingDimensions,
            sea_orm::sea_query::Expr::value(13)).filter(workspace_workspaces::Column::Id.eq(fixture.workspace_id)).exec(&ctx.db).await.unwrap();
        vectors::ActiveModel {
            workspace_id: Set(fixture.workspace_id), entity_id: Set(ids[0]), tenant_id: Set(fixture.tenant_id),
            embedding: Set(Some(sea_orm::entity::prelude::PgVector::from(vec![1.0_f32;13]))),
        }.insert(&ctx.db).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(index.clone()).await.unwrap().is_none());
        let partition = ConnectionTrait::query_one_raw(&ctx.db, Statement::from_string(sea_orm::DatabaseBackend::Postgres,
            format!("SELECT tableoid::regclass::text AS name FROM entity_embeddings WHERE workspace_id='{}' LIMIT 1",fixture.workspace_id))).await.unwrap().unwrap().try_get::<String>("","name").unwrap();
        let bad = format!("ysr_hnsw_{}_d13", fixture.workspace_id.simple());
        ConnectionTrait::execute_unprepared(&ctx.db,&format!("DROP INDEX CONCURRENTLY \"{bad}\"")).await.unwrap();
        assert!(ConnectionTrait::execute_unprepared(&ctx.db,&format!("CREATE UNIQUE INDEX CONCURRENTLY \"{bad}\" ON {partition}(tenant_id)")).await.is_err());
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(bad.clone()).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap(), "invalid promoted graph is rebuilt");
        ctx.db.execute_unprepared(&format!("ALTER TABLE {partition} RENAME TO \"expanded_\"\"p90\"" )).await.unwrap();
        ctx.db.execute_unprepared(&format!("DROP INDEX CONCURRENTLY \"{bad}\"" )).await.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(bad).await.unwrap().unwrap().try_get::<bool>("", "indisvalid").unwrap());
        ctx.db.execute_unprepared(&format!("ALTER TABLE \"expanded_\"\"p90\" RENAME TO {partition}" )).await.unwrap();
        ConnectionTrait::execute_unprepared(&ctx.db,&format!("CREATE INDEX CONCURRENTLY \"{index}\" ON {partition}(workspace_id)")).await.unwrap();
        let deletion = ctx.db.begin().await.unwrap();
        workspace_workspaces::Entity::delete_by_id(fixture.workspace_id).exec(&deletion).await.unwrap();
        let (maintenance, committed) = tokio::join!(
            entity_embeddings::maintain_workspace_indexes(&ctx.db),
            deletion.commit(),
        );
        committed.unwrap();
        maintenance.unwrap();
        entity_embeddings::maintain_workspace_indexes(&ctx.db).await.unwrap();
        assert!(exists(index).await.unwrap().is_none());
    }).await;
}

#[cfg(feature = "enterprise")]
async fn fixed_width_provider(
    width: usize,
) -> (OpenAiCompatibleProvider, crate::http_stub::HttpStub) {
    let server = crate::http_stub::HttpStub::start(axum::Router::new().route(
        "/embeddings",
        axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| async move {
                crate::http_stub::embeddings(&body, |_| vec![1.0_f32; width])
            },
        ),
    ))
    .await;
    let provider = crate::http_stub::openai_provider(&server.url, "fixed-width", width);
    (provider, server)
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

    boot_request::<App, _, _>(|request, ctx| async move {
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
            api_key: "test".into(),
            ..crate::http_stub::openai_config("http://unused.invalid", "reindex-bind-limit", 3)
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
    crate::requests::fixtures::insert_entity(
        &ctx.db,
        workspace_id,
        "note",
        serde_json::json!({ "title": title }),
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
                Ok(crate::http_stub::embeddings(&body, |_| vec![0.5_f32; 768]))
            }
        }),
    ))
    .await;
    let provider = crate::http_stub::openai_provider(&server.url, model, 768);
    (provider, server)
}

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
                crate::http_stub::embeddings(&body, |_| vec![0.5_f32; 768])
            }
        }),
    ))
    .await;
    let provider = crate::http_stub::openai_provider(&server.url, model, 768);
    GatedProvider {
        entered,
        release,
        provider,
        _server: server,
    }
}

/// Runs `reindex` and `modify` together and requires the run to be rejected because the workspace changed underneath it.
/// A row modified between the batch fetch and the write must be reported as a failure, not silently counted as reindexed: the workspace would restamp while the row still holds a vector from before the concurrent modification, the exact stamp/data mismatch the write-time model check exists to catch.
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
