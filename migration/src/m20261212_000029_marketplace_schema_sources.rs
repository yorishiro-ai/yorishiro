//! Keeps the source identity on each published version after its schema is deleted.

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
        let uuid = helpers::by_backend(manager, "UUID", "BLOB");
        // The UUID is a historical identity, so source deletion must neither clear it nor block.
        // The application writes the three columns together.
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "ALTER TABLE template_versions ADD COLUMN source_schema_id {uuid};
                 ALTER TABLE template_versions ADD COLUMN source_tenant_id {uuid};
                 ALTER TABLE template_versions ADD COLUMN source_schema_name TEXT;"
            ))
            .await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping marketplace schema sources would lose publication provenance".into(),
        ))
    }
}
