//! Preserves the highest issued version after individual versions are deleted.

use sea_orm_migration::prelude::*;

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(
            "ALTER TABLE schema_bodies ADD COLUMN last_issued_version INTEGER NOT NULL DEFAULT 0
                 CHECK (last_issued_version >= 0);
             UPDATE schema_bodies SET last_issued_version = COALESCE(
                 (SELECT MAX(version) FROM schema_schemas WHERE schema_body_id = schema_bodies.id),
                 0
             );",
        ).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping the schema version counter permits reusing issued versions".into(),
        ))
    }
}
