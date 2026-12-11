//! Stores the latest embedding result that belongs to the current entity and index generation.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let table = Alias::new("entity_entities");
        for column in [
            ColumnDef::new(Alias::new("embedding_result_token"))
                .text()
                .to_owned(),
            ColumnDef::new(Alias::new("embedding_result_revision"))
                .big_integer()
                .to_owned(),
            ColumnDef::new(Alias::new("embedding_result_failed"))
                .boolean()
                .to_owned(),
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(table.clone())
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        manager
            .create_index(
                Index::create()
                    .name("entity_entities_embedding_failures_idx")
                    .table(table)
                    .col(Alias::new("workspace_id"))
                    .col(Alias::new("embedding_result_revision"))
                    .and_where(Expr::col(Alias::new("embedding_result_failed")).eq(true))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping embedding results would lose failure state".into(),
        ))
    }
}
