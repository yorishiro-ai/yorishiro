//! Keeps why and when a document embedding failed, so a failure can be found and explained without the server log.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One column per statement: SQLite cannot add several in one `ALTER TABLE`.
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("entity_entities"))
                    .add_column(ColumnDef::new(Alias::new("embedding_result_error")).text())
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("entity_entities"))
                    .add_column(helpers::ts_tz_col(
                        manager,
                        Alias::new("embedding_result_failed_at"),
                    ))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["embedding_result_failed_at", "embedding_result_error"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("entity_entities"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
