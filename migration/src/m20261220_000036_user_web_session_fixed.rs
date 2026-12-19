//! Removes the per-user web session length: an IAM user's Web session is
//! twelve hours, like AWS's default IAM user console session.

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
                    .table(Alias::new("user_users"))
                    .drop_column(Alias::new("session_seconds"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("user_users"))
                    .add_column(ColumnDef::new(Alias::new("session_seconds")).integer())
                    .to_owned(),
            )
            .await
    }
}
