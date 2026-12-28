//! Lets a read across several workspaces see entity versions, as it sees the entities themselves.

use sea_orm_migration::prelude::*;

use crate::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(
            manager,
            "CREATE POLICY authorized_workspace_list ON entity_versions FOR SELECT TO yorishiro_app
             USING (workspace_id = ANY(NULLIF(current_setting('app.workspace_list', true), '')::uuid[])
             AND EXISTS (SELECT 1 FROM workspace_workspaces w WHERE w.id = entity_versions.workspace_id
                 AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(
            manager,
            "DROP POLICY authorized_workspace_list ON entity_versions;",
        )
        .await
    }
}
