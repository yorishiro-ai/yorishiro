//! Drops server-side inference: its jobs, its proposals and the per-workspace language-model credentials.
//! A client's own model fills missing fields through `get_entity_drift` and `update_entity`.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Proposals reference jobs, so they go first.
        for table in [
            "inference_proposals",
            "inference_jobs",
            "workspace_llm_keys",
        ] {
            manager
                .drop_table(
                    Table::drop()
                        .table(Alias::new(table))
                        .if_exists()
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping the inference tables cannot be reversed; their rows are gone".into(),
        ))
    }
}
