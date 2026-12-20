//! Adds the session token of a temporary credential, stored as a hash.
//!
//! A temporary credential is three parts: the public id, the secret and the
//! session token. Long-term keys keep no token, so the column stays nullable.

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
                    .add_column(ColumnDef::new(Alias::new("session_token_hash")).binary())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .drop_column(Alias::new("session_token_hash"))
                    .to_owned(),
            )
            .await
    }
}
