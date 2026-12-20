//! Resolves an access key by its public prefix for `SigV4` verification.
//!
//! The prefix arrives before the tenant is known, so the lookup reads through
//! RLS like `authenticate_access_key`. It returns the stored secret ciphertext,
//! which only the application can decrypt with its master key.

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
            "CREATE FUNCTION access_key_by_prefix(p_prefix text)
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
                     GRANT EXECUTE ON FUNCTION access_key_by_prefix(text) TO yorishiro_app;",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        helpers::pg_only(manager, "DROP FUNCTION access_key_by_prefix(text);").await
    }
}
