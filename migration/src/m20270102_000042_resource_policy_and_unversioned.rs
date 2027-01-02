//! A workspace's resource policy, and which stored entity versions were written while versioning was suspended.
//!
//! A suspended write replaces only such a version, so the ones written while versioning was enabled are kept.

use sea_orm_migration::prelude::*;

use super::helpers::{json_col, use_transaction};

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
                    .table(Alias::new("workspace_workspaces"))
                    .add_column(json_col(manager, Alias::new("resource_policy")))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("entity_versions"))
                    .add_column(
                        ColumnDef::new(Alias::new("unversioned"))
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (table, column) in [
            ("workspace_workspaces", "resource_policy"),
            ("entity_versions", "unversioned"),
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
