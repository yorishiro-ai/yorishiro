//! Gives each workspace's schema a stable identity across its versions.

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
            .create_table(
                Table::create()
                    .table(Alias::new("schema_bodies"))
                    .col(helpers::uuid_pk(manager))
                    .col(
                        helpers::uuid_col(manager, Alias::new("workspace_id"))
                            .not_null()
                            .unique_key(),
                    )
                    .col(ColumnDef::new(Alias::new("active_version")).integer())
                    .col(
                        helpers::json_col(manager, Alias::new("resource_tags"))
                            .not_null()
                            .default("{}"),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_schema_bodies_workspace_id")
                            .from(Alias::new("schema_bodies"), Alias::new("workspace_id"))
                            .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        // The active row supplies the ID; an archived-only workspace keeps its newest row's ID.
        manager.get_connection().execute_unprepared(
            "INSERT INTO schema_bodies (id, workspace_id, active_version)
             SELECT id, workspace_id, CASE WHEN status = 'active' THEN version END
             FROM (
                 SELECT id, workspace_id, version, status,
                        ROW_NUMBER() OVER (
                            PARTITION BY workspace_id
                            ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, version DESC, id DESC
                        ) AS choice
                 FROM schema_schemas
             ) AS versions
             WHERE choice = 1",
        ).await?;

        helpers::enable_rls_with_policy(
            manager,
            "schema_bodies",
            "workspace_isolation",
            "workspace_id",
            "app.current_workspace",
            true,
        )
        .await?;
        helpers::pg_only(manager,
            "CREATE POLICY authorized_workspace_list ON schema_bodies FOR SELECT TO yorishiro_app
             USING (workspace_id = ANY(NULLIF(current_setting('app.workspace_list', true), '')::uuid[])
             AND EXISTS (SELECT 1 FROM workspace_workspaces w WHERE w.id = schema_bodies.workspace_id
                 AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));",
        ).await?;
        helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", "schema_bodies").await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping schema bodies would lose resource tags".into(),
        ))
    }
}
