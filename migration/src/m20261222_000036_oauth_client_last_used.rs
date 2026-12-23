//! Records when an OAuth client was last seen, so stale registrations can be pruned without breaking live grants.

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
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("mcp_oauth_clients"))
                    .add_column(helpers::ts_tz_col(manager, Alias::new("last_used_at")))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("mcp_oauth_clients"))
                    .drop_column(Alias::new("last_used_at"))
                    .to_owned(),
            )
            .await
    }
}
