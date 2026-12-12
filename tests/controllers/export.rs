use axum::http::StatusCode;
use sea_orm::{ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};
use serde_json::{Value, json};
use uuid::Uuid;
use yorishiro::{
    App,
    models::{_entities::entity_entities::Column, entity_entities},
};

use crate::requests::{
    boot_request,
    fixtures::{TenantArgs, TestTenant},
};

#[tokio::test]
async fn export_uses_one_postgres_snapshot_across_schema_and_entity_reads() {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    use std::time::Duration;
    use yorishiro::models::schema_schemas;

    if !crate::require_postgres_backend() {
        return;
    }

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let writer = ctx.db.begin().await.unwrap();
        // Pause the real export at its entity read, after it has read the schemas.
        writer.execute_unprepared("LOCK TABLE entity_entities IN ACCESS EXCLUSIVE MODE").await.unwrap();
        let schema_id = Uuid::now_v7();
        let write = async {
            crate::requests::jobs::wait_until("the export entity read to reach the table lock", Duration::from_secs(5), || async {
                ctx.db.query_one_raw(sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres,
                    "SELECT 1 FROM pg_stat_activity WHERE datname = current_database() AND wait_event_type = 'Lock' AND query LIKE 'SELECT % FROM \"entity_entities\"%'"))
                    .await.unwrap().map(|_| ())
            }).await;
            // Direct write (c): the concurrent write must land while the export holds its snapshot, at the point the table lock pauses it, which no request can time.
            yorishiro::models::_entities::schema_bodies::Entity::insert(yorishiro::models::_entities::schema_bodies::ActiveModel {
                id: Set(schema_id), workspace_id: Set(tenant.workspace_id), tenant_id: Set(tenant.tenant_id),
                name: Set("snapshot-schema".into()), name_key: Set("snapshot-schema".into()), ..Default::default()
            }).exec(&writer).await.unwrap();
            schema_schemas::Entity::insert(schema_schemas::ActiveModel {
                id: Set(schema_id), tenant_id: Set(tenant.tenant_id), workspace_id: Set(tenant.workspace_id),
                schema_body_id: Set(schema_id),
                name: Set("new-note".into()), version: Set(1), status: Set("active".into()),
                origin_status: Set("detached".into()),
                definition: Set(json!({"name":"new-note","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}})),
                created_at: Set(chrono::Utc::now().into()),
                ..Default::default()
            }).exec(&writer).await.unwrap();
            entity_entities::Entity::insert(entity_entities::ActiveModel {
                id: Set(Uuid::now_v7()), workspace_id: Set(tenant.workspace_id), schema_id: Set(schema_id),
                schema_version: Set(1), entity_type: Set("note".into()), data: Set(json!({"title":"new"})),
                embedding_sync_token: Set(Uuid::now_v7().to_string()),
                created_at: Set(chrono::Utc::now().into()), updated_at: Set(chrono::Utc::now().into()),
                ..Default::default()
            }).exec(&writer).await.unwrap();
            writer.commit().await.unwrap();
        };
        let auth = format!("Bearer {}", tenant.api_key);
        let (export, ()) = tokio::join!(async { request.get("/api/export").add_header("Authorization", &auth).await }, write);
        export.assert_status_ok();
        assert!(!export.text().contains(&schema_id.to_string()), "the in-flight export must not include an entity whose schema it did not see");

        let next = request.get("/api/export").add_header("Authorization", &auth).await;
        next.assert_status_ok();
        assert_eq!(
            next.text().lines().filter(|line| line.contains(&schema_id.to_string())).count(),
            2
        );
    }).await;
}

#[tokio::test]
async fn export_orders_schema_history_by_version_across_pages_despite_renames() {
    use yorishiro::models::schema_schemas;

    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let mut ids: Vec<_> = (0..67).map(|_| Uuid::now_v7()).collect();
        ids.sort_by(|a, b| b.cmp(a));
        let body_id = ids[0];
        let expected: Vec<_> = (1..=67)
            .map(|version| (if version < 65 { "z-before" } else { "a-after" }, version))
            .collect();
        // Direct write (a): the test chooses the IDs, which no operation allows, to reverse UUID order against version order.
        yorishiro::models::_entities::schema_bodies::Entity::insert(yorishiro::models::_entities::schema_bodies::ActiveModel {
            id: Set(body_id), workspace_id: Set(tenant.workspace_id), tenant_id: Set(tenant.tenant_id),
            name: Set("history-schema".into()), name_key: Set("history-schema".into()), ..Default::default()
        }).exec(&ctx.db).await.unwrap();
        schema_schemas::Entity::insert_many(expected.iter().zip(ids).map(|(&(name, version), id)| {
            schema_schemas::ActiveModel {
                id: Set(id), tenant_id: Set(tenant.tenant_id), workspace_id: Set(tenant.workspace_id), schema_body_id: Set(body_id),
                name: Set(name.into()), version: Set(version), status: Set("archived".into()),
                origin_status: Set("detached".into()),
                definition: Set(json!({"name":name,"entity_types":{"note":{"fields":{"title":{"type":"string"}}}}})),
                created_at: Set(chrono::Utc::now().into()), updated_at: Set(Some(chrono::Utc::now().into())),
                ..Default::default()
            }
        })).exec(&ctx.db).await.unwrap();
        let response = request.get("/api/export")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        response.assert_status(StatusCode::OK);
        let rows: Vec<Value> = response.text().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        let actual: Vec<_> = rows.iter().map(|row| {
            assert_eq!(row["kind"], "schema");
            (row["record"]["name"].as_str().unwrap(), i32::try_from(row["record"]["version"].as_i64().unwrap()).unwrap())
        }).collect();
        assert_eq!(actual, expected);
    }).await;
}

#[tokio::test]
async fn export_pages_all_rows_and_rejects_byte_and_record_overflow() {
    boot_request::<App, _, _>(|request, ctx| async move {
        let tenant = TestTenant::create(&request, &ctx, TenantArgs::default()).await;
        let response = request.post("/api/schemas")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key))
            .json(&json!({"name":"bounded-export","entity_types":{"note":{"fields":{"title":{"type":"string"}}}}})).await;
        response.assert_status(StatusCode::CREATED);
        let schema_id: Uuid = serde_json::from_value(response.json::<Value>()["schema"]["schema_id"].clone()).unwrap();
        // Direct write (a): bulk rows with chosen IDs, which no operation allows; the request exercises the normal export endpoint.
        let make_row = |id| entity_entities::ActiveModel {
            id: Set(id), workspace_id: Set(tenant.workspace_id), schema_id: Set(schema_id),
            schema_version: Set(1), entity_type: Set("note".into()), data: Set(json!({"title":"small"})),
            embedding_sync_token: Set(Uuid::now_v7().to_string()),
            created_at: Set(chrono::Utc::now().into()), updated_at: Set(chrono::Utc::now().into()),
            ..Default::default()
        };
        let mut ids: Vec<_> = (0..65).map(|_| Uuid::now_v7()).collect();
        ids.sort();
        entity_entities::Entity::insert_many(ids.iter().copied().map(make_row)).exec(&ctx.db).await.unwrap();
        let export = request.get("/api/export")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        export.assert_status(StatusCode::OK);
        let rows: Vec<Value> = export.text().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(rows.len(), 66);
        assert_eq!(rows[0]["kind"], "schema");
        let exported: Vec<Uuid> = rows.iter().skip(1).map(|row| serde_json::from_value(row["record"]["entity_id"].clone()).unwrap()).collect();
        assert_eq!(exported, ids);
        assert!(rows.iter().all(|row| row["record"]["embedding_sync_token"].is_null()));

        // Direct write (a): the entity API rejects a payload this large, so the oversized body is stored directly.
        entity_entities::Entity::update_many()
            .col_expr(Column::Data, sea_orm::sea_query::Expr::value(json!({"title":"x".repeat(128 * 1024)})))
            .filter(Column::WorkspaceId.eq(tenant.workspace_id)).exec(&ctx.db).await.unwrap();
        request.get("/api/export")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        // Direct write (a): restores the small body after the oversized one, which the entity API would not accept.
        entity_entities::Entity::update_many()
            .col_expr(Column::Data, sea_orm::sea_query::Expr::value(json!({"title":"small"})))
            .filter(Column::WorkspaceId.eq(tenant.workspace_id)).exec(&ctx.db).await.unwrap();
        for chunk in (65..10_000).collect::<Vec<_>>().chunks(256) {
            entity_entities::Entity::insert_many(chunk.iter().map(|_| make_row(Uuid::now_v7())))
                .exec(&ctx.db).await.unwrap();
        }
        let overflow = request.get("/api/export")
            .add_header("Authorization", format!("Bearer {}", tenant.api_key)).await;
        overflow.assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        assert!(overflow.text().contains("10000 records"));
    }).await;
}
