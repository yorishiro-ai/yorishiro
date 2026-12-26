//! Adds entity provenance metadata and relation reference/verification stamps.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        add_column(
            manager,
            "entity_entities",
            helpers::json_col(manager, Alias::new("provenance")),
        )
        .await?;
        for column in [
            ColumnDef::new(Alias::new("reference_version"))
                .integer()
                .to_owned(),
            helpers::ts_tz_col(manager, Alias::new("reference_updated_at")),
            helpers::ts_tz_col(manager, Alias::new("referenced_at")),
            helpers::uuid_col(manager, Alias::new("verified_by")),
            ColumnDef::new(Alias::new("verification_method"))
                .text()
                .to_owned(),
            helpers::ts_tz_col(manager, Alias::new("verified_at")),
            ColumnDef::new(Alias::new("doubt_after")).date().to_owned(),
            ColumnDef::new(Alias::new("demotion_reason"))
                .text()
                .to_owned(),
            helpers::ts_tz_col(manager, Alias::new("demoted_at")),
        ] {
            add_column(manager, "entity_relations", column).await?;
        }
        set_relation_status_check(manager, true).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE entity_relations SET status = 'deprecated' WHERE status = 'reference'",
            )
            .await?;
        set_relation_status_check(manager, false).await?;
        for column in [
            "demoted_at",
            "demotion_reason",
            "doubt_after",
            "verified_at",
            "verification_method",
            "verified_by",
            "referenced_at",
            "reference_updated_at",
            "reference_version",
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("entity_relations"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("entity_entities"))
                    .drop_column(Alias::new("provenance"))
                    .to_owned(),
            )
            .await
    }
}

async fn add_column(
    manager: &SchemaManager<'_>,
    table: &str,
    column: ColumnDef,
) -> Result<(), DbErr> {
    // SQLite accepts only one ADD COLUMN per ALTER TABLE statement.
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new(table))
                .add_column(column)
                .to_owned(),
        )
        .await?;
    Ok(())
}

async fn set_relation_status_check(
    manager: &SchemaManager<'_>,
    include_reference: bool,
) -> Result<(), DbErr> {
    let allowed = if include_reference {
        "('active', 'deprecated', 'archived', 'reference')"
    } else {
        "('active', 'deprecated', 'archived')"
    };
    let db = manager.get_connection();
    if manager.get_database_backend() == DbBackend::Postgres {
        db.execute_unprepared(&format!(
            "ALTER TABLE entity_relations DROP CONSTRAINT content_relations_status_check;
             ALTER TABLE entity_relations ADD CONSTRAINT content_relations_status_check
             CHECK (status IN {allowed});"
        ))
        .await?;
        return Ok(());
    }
    let from = if include_reference {
        "status IN ('active', 'deprecated', 'archived')"
    } else {
        "status IN ('active', 'deprecated', 'archived', 'reference')"
    };
    let to = format!("status IN {allowed}");
    let quote = |sql: &str| sql.replace('\'', "''");
    let from_sql = quote(from);
    let to_sql = quote(&to);
    // SQLite has no ALTER CONSTRAINT; update the table definition in place and force a reparse.
    db.execute_unprepared("PRAGMA writable_schema = ON").await?;
    let edited = db
        .execute_unprepared(&format!(
            "UPDATE sqlite_schema SET sql = replace(sql, '{from_sql}', '{to_sql}')
             WHERE type = 'table' AND name = 'entity_relations'
               AND instr(sql, '{from_sql}') > 0"
        ))
        .await;
    db.execute_unprepared("PRAGMA writable_schema = RESET")
        .await?;
    if edited?.rows_affected() != 1 {
        return Err(DbErr::Migration(
            "entity_relations status check constraint not found or changed".into(),
        ));
    }
    Ok(())
}
