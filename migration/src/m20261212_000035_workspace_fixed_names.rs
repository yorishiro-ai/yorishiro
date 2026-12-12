//! Gives workspaces immutable names independent of display tags.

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
        let table = Alias::new("workspace_workspaces");
        // SQLite requires a default when adding NOT NULL columns to an existing table.
        for column in ["name", "name_key"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(table.clone())
                        .add_column(
                            ColumnDef::new(Alias::new(column))
                                .text()
                                .not_null()
                                .default(""),
                        )
                        .to_owned(),
                )
                .await?;
        }
        // Derive names from the UUID so repeated or invalid display tags cannot collide.
        let id_hex = helpers::by_backend(
            manager,
            "replace(CAST(id AS text), '-', '')",
            "lower(hex(id))",
        );
        manager
            .get_connection()
            .execute_unprepared(&format!(
                "UPDATE workspace_workspaces
                 SET name = 'workspace-' || {id_hex}, name_key = 'workspace-' || {id_hex}"
            ))
            .await?;
        helpers::pg_only(
            manager,
            "ALTER TABLE workspace_workspaces
             ALTER COLUMN name DROP DEFAULT, ALTER COLUMN name_key DROP DEFAULT",
        )
        .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_workspace_workspaces_tenant_id_name_key")
                    .table(table)
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("name_key"))
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping workspace names would lose resource identities".into(),
        ))
    }
}
