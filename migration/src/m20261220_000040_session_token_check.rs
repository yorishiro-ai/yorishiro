//! Verifies the session token of a temporary credential.
//!
//! `authenticate_access_key` now takes the hash of the presented token and
//! matches it when the key has one. `access_key_by_prefix` returns the stored
//! token hash so a signed request can be checked the same way.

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

                     DROP FUNCTION access_key_by_prefix(text);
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
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(
            manager,
            "DROP FUNCTION access_key_by_prefix(text);
             CREATE FUNCTION access_key_by_prefix(p_prefix text)
             RETURNS TABLE (id uuid, tenant_id uuid, user_id uuid, secret_ciphertext bytea)
             LANGUAGE sql
             SECURITY DEFINER
             SET search_path = pg_catalog, public, pg_temp
             AS $$
               SELECT k.id, k.tenant_id, k.user_id, k.secret_ciphertext
               FROM access_keys k
               WHERE k.key_prefix = p_prefix AND k.revoked_at IS NULL AND k.enabled
                 AND (k.expires_at IS NULL OR k.expires_at > CURRENT_TIMESTAMP)
             $$;
             REVOKE ALL ON FUNCTION access_key_by_prefix(text) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION access_key_by_prefix(text) TO yorishiro_app;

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
        .await
    }
}
