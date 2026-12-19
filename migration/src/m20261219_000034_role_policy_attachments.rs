//! Adds the policies attached to an IAM role, shaped like the user and group attachments.

use sea_orm_migration::prelude::*;

use super::helpers::{created_at, enable_rls_with_policy, grant, uuid_col, uuid_pk};

const MUTABLE: &str = "SELECT, INSERT, UPDATE, DELETE";

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(uuid_pk(manager))
                    .col(uuid_col(manager, Alias::new("tenant_id")).not_null())
                    .col(uuid_col(manager, Alias::new("role_id")).not_null())
                    .col(uuid_col(manager, Alias::new("policy_id")).not_null())
                    .col(created_at(manager))
                    .foreign_key(
                        ForeignKey::create()
                            .from_tbl(Alias::new("iam_role_policy_attachments"))
                            .from_col(Alias::new("tenant_id"))
                            .to_tbl(Alias::new("tenant_tenants"))
                            .to_col(Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .from_tbl(Alias::new("iam_role_policy_attachments"))
                            .from_col(Alias::new("role_id"))
                            .to_tbl(Alias::new("iam_roles"))
                            .to_col(Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_iam_role_policy_attachments_subjects")
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("role_id"))
                    .col(Alias::new("policy_id"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_iam_role_policy_attachments_reverse")
                    .table(Alias::new("iam_role_policy_attachments"))
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("policy_id"))
                    .to_owned(),
            )
            .await?;
        enable_rls_with_policy(
            manager,
            "iam_role_policy_attachments",
            "tenant_isolation",
            "tenant_id",
            "app.current_tenant",
            false,
        )
        .await?;
        grant(manager, MUTABLE, "iam_role_policy_attachments").await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("iam_role_policy_attachments"))
                    .to_owned(),
            )
            .await
    }
}
