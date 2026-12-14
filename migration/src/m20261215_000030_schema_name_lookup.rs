//! Tenant-wide schema name lookup for import, which writes through workspace-isolated RLS.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        crate::helpers::pg_only(
            manager,
            "
            CREATE FUNCTION schema_body_name_taken(p_tenant_id uuid, p_name_key text)
            RETURNS boolean
            LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
            AS $$
              SELECT EXISTS (
                SELECT 1 FROM public.schema_bodies b
                WHERE b.tenant_id = p_tenant_id
                  AND b.name_key = p_name_key
                  AND (NULLIF(current_setting('app.current_tenant', true), '') IS NULL
                       OR b.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid)
              )
            $$;
            REVOKE ALL ON FUNCTION schema_body_name_taken(uuid, text) FROM PUBLIC;
            GRANT EXECUTE ON FUNCTION schema_body_name_taken(uuid, text) TO yorishiro_app;
        ",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        crate::helpers::pg_only(
            manager,
            "DROP FUNCTION IF EXISTS schema_body_name_taken(uuid, text);",
        )
        .await
    }
}
