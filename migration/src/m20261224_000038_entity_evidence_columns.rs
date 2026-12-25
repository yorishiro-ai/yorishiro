//! Columns that record per-entity evidence.
//!
//! - Why and when a document embedding failed, so a failure can be found and explained without the server log.
//! - The `updated_at` of an entity's last change that counts for staleness, and the same value on a relation as it was when the reference was recorded, so a relation stays fresh when its target changes only in fields marked `x-stale: false`.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

/// Columns added to existing tables, in the order they are added.
const ADDED_COLUMNS: [(&str, &str); 4] = [
    ("entity_entities", "embedding_result_error"),
    ("entity_entities", "embedding_result_failed_at"),
    ("entity_entities", "stale_basis"),
    ("entity_relations", "reference_basis"),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // One column per statement: SQLite cannot add several in one `ALTER TABLE`.
        for (table, column) in ADDED_COLUMNS {
            let definition = if column == "embedding_result_error" {
                ColumnDef::new(Alias::new(column)).text().to_owned()
            } else {
                helpers::ts_tz_col(manager, Alias::new(column))
            };
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .add_column(definition)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (table, column) in ADDED_COLUMNS.iter().rev() {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(*table))
                        .drop_column(Alias::new(*column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
