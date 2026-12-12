//! Enforces schema version ownership and a single active version.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DbBackend, Statement};

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(
            "UPDATE schema_schemas AS s SET status = 'archived'
             WHERE s.status = 'active' AND EXISTS (
                 SELECT 1 FROM schema_schemas newer
                 WHERE newer.workspace_id = s.workspace_id AND newer.status = 'active'
                   AND (newer.version, newer.id) > (s.version, s.id)
             );
             ALTER TABLE schema_bodies DROP COLUMN active_version;
             ALTER TABLE schema_schemas ALTER COLUMN schema_body_id SET NOT NULL;",
        )
        .await?;
        let constraint = "CONSTRAINT fk_schema_schemas_body
            FOREIGN KEY (workspace_id, schema_body_id)
            REFERENCES schema_bodies (workspace_id, id) ON DELETE CASCADE";
        if manager.get_database_backend() == DbBackend::Postgres {
            db.execute_unprepared(&format!(
                "ALTER TABLE schema_bodies ADD CONSTRAINT schema_bodies_workspace_body_key UNIQUE (workspace_id, id);
                 ALTER TABLE schema_schemas ADD {constraint};",
            )).await?;
        } else {
            db.execute_unprepared(
                "CREATE UNIQUE INDEX schema_bodies_workspace_body_key ON schema_bodies (workspace_id, id)",
            ).await?;
            // This adds a table constraint without dropping the version table and its dependent rows.
            db.execute_unprepared("PRAGMA writable_schema = ON").await?;
            let edited = db
                .execute_unprepared(&format!(
                    "UPDATE sqlite_schema SET sql = substr(rtrim(sql), 1, length(rtrim(sql)) - 1)
                     || ', {constraint})'
                 WHERE type = 'table' AND name = 'schema_schemas' AND substr(rtrim(sql), -1) = ')'",
                ))
                .await;
            db.execute_unprepared("PRAGMA writable_schema = RESET")
                .await?;
            if edited?.rows_affected() != 1
                || db
                    .query_one_raw(Statement::from_string(
                        DbBackend::Sqlite,
                        "PRAGMA foreign_key_check",
                    ))
                    .await?
                    .is_some()
            {
                return Err(DbErr::Migration("invalid schema version ownership".into()));
            }
        }
        // On SQLite this also advances the schema cookie after the in-place constraint edit.
        db.execute_unprepared(
            "CREATE UNIQUE INDEX schema_schemas_one_active_version
             ON schema_schemas (workspace_id) WHERE status = 'active'",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "schema version ownership cannot be rolled back".into(),
        ))
    }
}
