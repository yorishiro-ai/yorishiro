use sea_orm::{
    ConnectionTrait, DbErr, ExprTrait,
    sea_query::{Expr, Query},
};
use uuid::Uuid;

/// Inserts a snapshot from the current entity row in one statement.
/// `SeaQuery` keeps the read and insert atomic on both supported backends.
pub(super) async fn insert_snapshot(
    conn: &impl ConnectionTrait,
    workspace_id: Uuid,
    entity_id: Uuid,
    job_id: Uuid,
) -> Result<u64, DbErr> {
    use crate::models::_entities::{entity_entities, entity_snapshots};
    let mut source = Query::select()
        .expr(Expr::val(crate::db::ordered_id()))
        .expr(Expr::val(job_id))
        .columns([
            entity_entities::Column::WorkspaceId,
            entity_entities::Column::Id,
            entity_entities::Column::SchemaId,
            entity_entities::Column::SchemaVersion,
            entity_entities::Column::Data,
        ])
        .expr(Expr::val(crate::data::time::now()))
        .from(entity_entities::Entity)
        .and_where(Expr::col(entity_entities::Column::WorkspaceId).eq(workspace_id))
        .and_where(Expr::col(entity_entities::Column::Id).eq(entity_id))
        .and_where(Expr::col(entity_entities::Column::DeletedAt).is_null())
        .to_owned();
    // Keep the source entity's schema reference live until its snapshot commits.
    if crate::db::is_postgres(conn) {
        source.lock(sea_orm::sea_query::LockType::Update);
    }
    let insert = Query::insert()
        .into_table(entity_snapshots::Entity)
        .columns([
            entity_snapshots::Column::Id,
            entity_snapshots::Column::JobId,
            entity_snapshots::Column::WorkspaceId,
            entity_snapshots::Column::EntityId,
            entity_snapshots::Column::SchemaId,
            entity_snapshots::Column::SchemaVersion,
            entity_snapshots::Column::Data,
            entity_snapshots::Column::CreatedAt,
        ])
        .select_from(source)
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .to_owned();
    conn.execute(&insert)
        .await
        .map(|result| result.rows_affected())
}
