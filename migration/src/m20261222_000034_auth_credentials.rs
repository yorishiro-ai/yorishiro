//! Stores credential material and installs the PostgreSQL lookup functions that read it, and records when an OAuth client was last seen so stale registrations can be pruned without breaking live grants.
//! The function definitions and grants use PostgreSQL DDL because `SeaORM` does not express `SECURITY DEFINER` or function privileges.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for column in ["secret_ciphertext", "session_token_hash"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("access_keys"))
                        .add_column(ColumnDef::new(Alias::new(column)).binary())
                        .to_owned(),
                )
                .await?;
        }
        helpers::pg_only(
            manager,
            "CREATE FUNCTION authenticate_access_key(p_key_hash bytea, p_kind text, p_session_token_hash bytea)
                     RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid)
                     LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp
                     AS $$
                       SELECT k.id, k.tenant_id, k.user_id FROM public.access_keys k
                       WHERE k.key_hash = p_key_hash AND k.kind = p_kind AND k.revoked_at IS NULL
                         AND k.enabled AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
                         AND (k.session_token_hash IS NULL OR k.session_token_hash = p_session_token_hash)
                     $$;
                     REVOKE ALL ON FUNCTION authenticate_access_key(bytea, text, bytea) FROM PUBLIC;
                     GRANT EXECUTE ON FUNCTION authenticate_access_key(bytea, text, bytea) TO yorishiro_app;
                     -- Only the three-argument form is called; the two-argument one would be a second privileged way in.
                     DROP FUNCTION authenticate_access_key(bytea, text);

                     CREATE FUNCTION access_key_by_prefix(p_prefix text)
                     RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid, secret_ciphertext bytea, session_token_hash bytea)
                     LANGUAGE sql
                     SECURITY DEFINER
                     SET search_path = pg_catalog, public, pg_temp
                     AS $$
                       SELECT k.id, k.tenant_id, k.user_id, k.secret_ciphertext, k.session_token_hash
                       FROM access_keys k
                       WHERE k.key_prefix = p_prefix AND k.revoked_at IS NULL AND k.enabled
                         AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
                     $$;

                     REVOKE ALL ON FUNCTION access_key_by_prefix(text) FROM PUBLIC;
                     GRANT EXECUTE ON FUNCTION access_key_by_prefix(text) TO yorishiro_app;",
        )
        .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("mcp_oauth_clients"))
                    .add_column(helpers::ts_tz_col(manager, Alias::new("last_used_at")))
                    .to_owned(),
            )
            .await?;
        // The long-term key an OAuth connection was made as, on every session and refresh token of it.
        // It is separate from the issuer chain so cleaning up an expired link cannot detach what the key must still end.
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .add_column(helpers::uuid_col(manager, Alias::new("oauth_key_id")))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("access_keys_oauth_key_id")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("oauth_key_id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("access_keys_oauth_key_id")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .drop_column(Alias::new("oauth_key_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("mcp_oauth_clients"))
                    .drop_column(Alias::new("last_used_at"))
                    .to_owned(),
            )
            .await?;
        helpers::pg_only(
            manager,
            "DROP FUNCTION access_key_by_prefix(text);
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
             DROP FUNCTION authenticate_access_key(bytea, text, bytea);",
        )
        .await?;
        for column in ["session_token_hash", "secret_ciphertext"] {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new("access_keys"))
                        .drop_column(Alias::new(column))
                        .to_owned(),
                )
                .await?;
        }
        Ok(())
    }
}
