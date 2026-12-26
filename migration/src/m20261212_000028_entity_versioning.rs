//! Adds the workspace versioning state, per-entity version counters and delete markers, and the entity version history.

use super::helpers;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(up_versioning(manager)).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(down_versioning(manager)).await?;
        Ok(())
    }
}

async fn up_versioning(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let connection = manager.get_connection();
    connection
        .execute_unprepared(
            "ALTER TABLE workspace_workspaces ADD COLUMN versioning TEXT NOT NULL DEFAULT 'disabled'",
        )
        .await?;
    connection
        .execute_unprepared(
            "ALTER TABLE entity_entities ADD COLUMN version INTEGER NOT NULL DEFAULT 1",
        )
        .await?;
    connection
        .execute_unprepared(&format!(
            "ALTER TABLE entity_entities ADD COLUMN deleted_at {}",
            helpers::by_backend(manager, "TIMESTAMPTZ", "TEXT")
        ))
        .await?;

    manager
        .create_table(
            Table::create()
                .table(Alias::new("entity_versions"))
                .col(helpers::uuid_pk(manager))
                .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("entity_id")).not_null())
                .col(ColumnDef::new(Alias::new("version")).integer().not_null())
                .col(helpers::uuid_col(manager, Alias::new("schema_id")).not_null())
                .col(
                    ColumnDef::new(Alias::new("schema_version"))
                        .integer()
                        .not_null(),
                )
                .col(helpers::json_col(manager, Alias::new("data")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("created_by")))
                .col(helpers::created_at(manager))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_versions_workspace_id")
                        .from(Alias::new("entity_versions"), Alias::new("workspace_id"))
                        .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_versions_entity_id")
                        .from(Alias::new("entity_versions"), Alias::new("entity_id"))
                        .to(Alias::new("entity_entities"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_versions_schema_version")
                        .from_tbl(Alias::new("entity_versions"))
                        .from_col(Alias::new("workspace_id"))
                        .from_col(Alias::new("schema_id"))
                        .from_col(Alias::new("schema_version"))
                        .to_tbl(Alias::new("schema_schemas"))
                        .to_col(Alias::new("workspace_id"))
                        .to_col(Alias::new("schema_body_id"))
                        .to_col(Alias::new("version")),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_versions_created_by")
                        .from(Alias::new("entity_versions"), Alias::new("created_by"))
                        .to(Alias::new("user_users"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::SetNull),
                )
                .index(
                    Index::create()
                        .name("entity_versions_unique")
                        .unique()
                        .col(Alias::new("workspace_id"))
                        .col(Alias::new("entity_id"))
                        .col(Alias::new("version")),
                )
                .to_owned(),
        )
        .await?;

    helpers::enable_rls_with_policy(
        manager,
        "entity_versions",
        "workspace_isolation",
        "workspace_id",
        "app.current_workspace",
        false,
    )
    .await?;

    helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", "entity_versions").await?;
    // A delete marker keeps its entity row, so its vectors are removed explicitly instead of by cascade.
    helpers::grant(manager, "DELETE", "entity_embeddings").await?;
    Ok(())
}

async fn down_versioning(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("entity_versions"))
                .to_owned(),
        )
        .await?;
    let connection = manager.get_connection();
    connection
        .execute_unprepared("ALTER TABLE entity_entities DROP COLUMN version")
        .await?;
    // Without `deleted_at` a delete marker reads as a live entity again.
    // The drops above locked the table, so no entity can be soft-deleted after this check, and refusing rolls them back.
    let deleted = Query::select()
        .expr(Expr::val(1))
        .from(Alias::new("entity_entities"))
        .and_where(Expr::col(Alias::new("deleted_at")).is_not_null())
        .limit(1)
        .to_owned();
    if manager
        .get_connection()
        .query_one(&deleted)
        .await?
        .is_some()
    {
        return Err(DbErr::Migration(
            "entity versioning cannot be reversed while soft-deleted entities exist".into(),
        ));
    }
    connection
        .execute_unprepared("ALTER TABLE entity_entities DROP COLUMN deleted_at")
        .await?;
    connection
        .execute_unprepared("ALTER TABLE workspace_workspaces DROP COLUMN versioning")
        .await?;
    Ok(())
}
