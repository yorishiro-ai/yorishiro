//! Adds the recoverable secret material that `SigV4` verification needs.
//!
//! The column stays nullable: rows issued before this migration keep only their hash.

use sea_orm_migration::prelude::*;

use super::helpers::use_transaction;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .add_column(ColumnDef::new(Alias::new("secret_ciphertext")).binary())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .drop_column(Alias::new("secret_ciphertext"))
                    .to_owned(),
            )
            .await
    }
}
