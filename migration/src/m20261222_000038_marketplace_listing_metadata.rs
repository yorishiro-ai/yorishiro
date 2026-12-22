//! Adds marketplace-only listing metadata, separate from the library item's own description and categories.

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
        let description = ColumnDef::new(Alias::new("listing_description"))
            .text()
            .to_owned();
        let tags = helpers::json_col(manager, Alias::new("listing_tags"));
        for column in [description, tags] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("template_templates"))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["listing_description", "listing_tags"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("template_templates"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
