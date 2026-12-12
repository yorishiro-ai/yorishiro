//! Adds resource tags and moves user display names into the `Name` tag.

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
        for table in [
            "user_users",
            "iam_groups",
            "tenant_tenants",
            "workspace_workspaces",
            "iam_policies",
        ] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .add_column(
                            helpers::json_col(manager, Alias::new("resource_tags"))
                                .not_null()
                                .default("{}"),
                        )
                        .to_owned(),
                )
                .await?;
        }
        // The two backends use different JSON constructors for the one-time backfill.
        let tags = helpers::by_backend(
            manager,
            "jsonb_build_object('Name', display_name)",
            "json_object('Name', display_name)",
        );
        manager
            .exec_stmt(
                Query::update()
                    .table(Alias::new("user_users"))
                    .value(Alias::new("resource_tags"), Expr::cust(tags))
                    .and_where(Expr::col(Alias::new("display_name")).is_not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("user_users"))
                    .drop_column(Alias::new("display_name"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping resource tags would lose data".into(),
        ))
    }
}
