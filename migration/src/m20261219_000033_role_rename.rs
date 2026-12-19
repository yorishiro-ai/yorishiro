//! Renames workload roles to IAM roles: `iam_workload_roles` becomes `iam_roles`
//! and `access_keys.workload_role_id` becomes `access_keys.role_id`.
//!
//! The PostgreSQL foreign-key constraint keeps the name it was created with;
//! it is an internal name that no code reads.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let mut rename = Table::rename();
        rename.table(Alias::new("iam_workload_roles"), Alias::new("iam_roles"));
        manager.exec_stmt(rename).await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .rename_column(Alias::new("workload_role_id"), Alias::new("role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("role_id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("idx_access_keys_role")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .rename_column(Alias::new("role_id"), Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        let mut rename = Table::rename();
        rename.table(Alias::new("iam_roles"), Alias::new("iam_workload_roles"));
        manager.exec_stmt(rename).await
    }
}
