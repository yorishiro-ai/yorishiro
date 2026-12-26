//! A workspace has one schema, so a fork follows its source workspace's latest active version whatever name that version carries.
//! The lookup function no longer takes a name.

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
            "DROP FUNCTION workspace_schema_fork_latest_source(uuid, uuid, text);
             CREATE FUNCTION workspace_schema_fork_latest_source(p_tenant_id uuid, p_source_workspace_id uuid)
             RETURNS SETOF schema_schemas
             LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
               SELECT s.* FROM schema_schemas s
                WHERE s.tenant_id = p_tenant_id
                  AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
                  AND s.workspace_id = p_source_workspace_id
                  AND s.status = 'active'
                ORDER BY s.version DESC
                LIMIT 1;
             $$;
             REVOKE ALL ON FUNCTION workspace_schema_fork_latest_source(uuid, uuid) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION workspace_schema_fork_latest_source(uuid, uuid) TO yorishiro_app;",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(
            manager,
            "DROP FUNCTION workspace_schema_fork_latest_source(uuid, uuid);
             CREATE FUNCTION workspace_schema_fork_latest_source(p_tenant_id uuid, p_source_workspace_id uuid, p_source_schema_name text)
             RETURNS SETOF schema_schemas
             LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
               SELECT s.* FROM schema_schemas s
                WHERE s.tenant_id = p_tenant_id
                  AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
                  AND s.workspace_id = p_source_workspace_id
                  AND s.name = p_source_schema_name
                  AND s.status = 'active'
                ORDER BY s.version DESC
                LIMIT 1;
             $$;
             REVOKE ALL ON FUNCTION workspace_schema_fork_latest_source(uuid, uuid, text) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION workspace_schema_fork_latest_source(uuid, uuid, text) TO yorishiro_app;",
        )
        .await
    }
}
