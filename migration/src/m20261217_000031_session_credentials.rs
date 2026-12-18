//! Adds what temporary credentials need: issuance records, workload roles,
//! optional session lifetimes for users and workload roles and MCP OAuth clients.

use sea_orm_migration::prelude::*;

use super::helpers::{created_at, json_col, uuid_col, uuid_pk};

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
                    .table(Alias::new("iam_workload_roles"))
                    .col(uuid_pk(manager))
                    .col(uuid_col(manager, Alias::new("tenant_id")).not_null())
                    .col(ColumnDef::new(Alias::new("issuer")).text().not_null())
                    .col(ColumnDef::new(Alias::new("audience")).text().not_null())
                    .col(ColumnDef::new(Alias::new("subject")).text().not_null())
                    .col(
                        ColumnDef::new(Alias::new("public_key_pem"))
                            .text()
                            .not_null(),
                    )
                    .col(ColumnDef::new(Alias::new("policy")).text().not_null())
                    .col(ColumnDef::new(Alias::new("session_seconds")).integer())
                    .col(created_at(manager))
                    .foreign_key(
                        ForeignKey::create()
                            .from(Alias::new("iam_workload_roles"), Alias::new("tenant_id"))
                            .to(Alias::new("tenant_tenants"), Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        // One statement per column: SQLite allows a single ADD COLUMN per ALTER.
        for column in [
            ColumnDef::new(Alias::new("session_source"))
                .string()
                .to_owned(),
            uuid_col(manager, Alias::new("session_issuer_key_id")),
            uuid_col(manager, Alias::new("workload_role_id")),
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("access_keys"))
                        .add_column(column)
                        .to_owned(),
                )
                .await?;
        }
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("user_users"))
                    .add_column(ColumnDef::new(Alias::new("session_seconds")).integer())
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("mcp_oauth_clients"))
                    .col(uuid_pk(manager))
                    .col(json_col(manager, Alias::new("redirect_uris")).not_null())
                    .col(created_at(manager))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("mcp_oauth_clients"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("user_users"))
                    .drop_column(Alias::new("session_seconds"))
                    .to_owned(),
            )
            .await?;
        // Keys issued through a workload role cannot outlive the role.
        manager
            .exec_stmt(
                Query::delete()
                    .from_table(Alias::new("access_keys"))
                    .and_where(Expr::col(Alias::new("workload_role_id")).is_not_null())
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
        for column in [
            "workload_role_id",
            "session_issuer_key_id",
            "session_source",
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("access_keys"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("iam_workload_roles"))
                    .to_owned(),
            )
            .await
    }
}
