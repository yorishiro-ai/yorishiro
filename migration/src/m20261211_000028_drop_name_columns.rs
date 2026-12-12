//! Moves the names of tenants, workspaces and access keys into the `Name` resource tag and drops the columns.

use sea_orm_migration::prelude::*;

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .add_column(
                        helpers::json_col(manager, Alias::new("resource_tags"))
                            .not_null()
                            .default("{}"),
                    )
                    .to_owned(),
            )
            .await?;
        // A `Name` tag that already exists wins over the column: PostgreSQL keeps the right operand of `||`, and SQLite's `json_insert` never overwrites.
        let tags = helpers::by_backend(
            manager,
            "jsonb_build_object('Name', name) || resource_tags",
            "json_insert(resource_tags, '$.Name', name)",
        );
        for table in ["tenant_tenants", "workspace_workspaces", "access_keys"] {
            manager
                .exec_stmt(
                    Query::update()
                        .table(Alias::new(table))
                        .value(Alias::new("resource_tags"), Expr::cust(tags))
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_index(
                Index::drop()
                    .name("workspace_workspaces_tenant_id_name_key")
                    .table(Alias::new("workspace_workspaces"))
                    .to_owned(),
            )
            .await?;
        for table in ["tenant_tenants", "workspace_workspaces", "access_keys"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .drop_column(Alias::new("name"))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "names moved into the Name tag cannot be restored as unique columns".into(),
        ))
    }
}
