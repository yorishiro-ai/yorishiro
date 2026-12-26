use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .add_column(
                        ColumnDef::new(Alias::new("kind"))
                            .text()
                            .not_null()
                            .default("legacy"),
                    )
                    .to_owned(),
            )
            .await?;
        crate::helpers::pg_only(
            manager,
            "
            CREATE FUNCTION authenticate_access_key(p_key_hash bytea, p_kind text)
            RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid)
            LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
            AS $$
              SELECT k.id, k.tenant_id, k.user_id FROM public.access_keys k
              WHERE k.key_hash = p_key_hash AND k.kind = p_kind AND k.revoked_at IS NULL
                AND k.enabled AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
            $$;
            REVOKE ALL ON FUNCTION authenticate_access_key(bytea, text) FROM PUBLIC;
            GRANT EXECUTE ON FUNCTION authenticate_access_key(bytea, text) TO yorishiro_app;
            -- Only the two-argument form is called; the original one-argument function would be a second privileged way in.
            DROP FUNCTION authenticate_access_key(bytea);
        ",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        crate::helpers::pg_only(
            manager,
            "
            CREATE FUNCTION authenticate_access_key(p_key_hash bytea)
            RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid)
            LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
            AS $$
              SELECT k.id, k.tenant_id, k.user_id FROM public.access_keys k
              WHERE k.key_hash = p_key_hash AND k.revoked_at IS NULL AND k.enabled
                AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
            $$;
            REVOKE ALL ON FUNCTION authenticate_access_key(bytea) FROM PUBLIC;
            GRANT EXECUTE ON FUNCTION authenticate_access_key(bytea) TO yorishiro_app;
            DROP FUNCTION authenticate_access_key(bytea, text);
        ",
        )
        .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .drop_column(Alias::new("kind"))
                    .to_owned(),
            )
            .await
    }
}
