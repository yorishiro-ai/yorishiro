//! Gives each schema body an immutable name unique within its tenant.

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
        let conn = manager.get_connection();
        let tenant_column = helpers::by_backend(
            manager,
            "UUID",
            "BLOB NOT NULL DEFAULT X'00000000000000000000000000000000'",
        );
        let id_hex = helpers::by_backend(
            manager,
            "replace(CAST(id AS text), '-', '')",
            "lower(hex(id))",
        );
        conn.execute_unprepared(&format!(
            "ALTER TABLE schema_bodies ADD COLUMN tenant_id {tenant_column};
             ALTER TABLE schema_bodies ADD COLUMN name TEXT NOT NULL DEFAULT '';
             ALTER TABLE schema_bodies ADD COLUMN name_key TEXT NOT NULL DEFAULT '';
             UPDATE schema_bodies
             SET tenant_id = (SELECT w.tenant_id FROM workspace_workspaces w
                              WHERE w.id = schema_bodies.workspace_id),
                 name = 'schema-' || {id_hex},
                 name_key = 'schema-' || {id_hex};"
        ))
        .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_schema_bodies_tenant_id_name_key")
                    .table(Alias::new("schema_bodies"))
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("name_key"))
                    .unique()
                    .to_owned(),
            )
            .await?;

        // Restrict identity changes without rebuilding the referenced SQLite table.
        helpers::pg_only(manager, POSTGRES_IDENTITY).await?;
        helpers::sqlite_only(manager, SQLITE_IDENTITY).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping schema names would lose resource identities".into(),
        ))
    }
}

const POSTGRES_IDENTITY: &str = r#"
    ALTER TABLE schema_bodies ALTER COLUMN tenant_id SET NOT NULL,
        ALTER COLUMN name DROP DEFAULT, ALTER COLUMN name_key DROP DEFAULT;
    CREATE FUNCTION validate_schema_body_identity() RETURNS trigger
    LANGUAGE plpgsql AS $$
    BEGIN
        IF TG_OP = 'UPDATE' THEN
            IF ROW(NEW.tenant_id, NEW.workspace_id, NEW.name, NEW.name_key)
               IS DISTINCT FROM ROW(OLD.tenant_id, OLD.workspace_id, OLD.name, OLD.name_key) THEN
                RAISE EXCEPTION 'schema identity is immutable' USING ERRCODE = '23514';
            END IF;
        ELSIF NEW.name = '' OR NEW.name_key <> lower(NEW.name COLLATE "C") OR NOT EXISTS (
            SELECT 1 FROM workspace_workspaces w
            WHERE w.id = NEW.workspace_id AND w.tenant_id = NEW.tenant_id
        ) THEN
            RAISE EXCEPTION 'invalid schema identity' USING ERRCODE = '23514';
        END IF;
        RETURN NEW;
    END;
    $$;
    CREATE TRIGGER schema_body_identity BEFORE INSERT OR UPDATE OF tenant_id, workspace_id, name, name_key
    ON schema_bodies FOR EACH ROW EXECUTE FUNCTION validate_schema_body_identity();"#;

const SQLITE_IDENTITY: &str = "
    CREATE TRIGGER schema_body_identity_insert BEFORE INSERT ON schema_bodies
    WHEN NEW.name = '' OR NEW.name_key <> lower(NEW.name) OR NOT EXISTS (
        SELECT 1 FROM workspace_workspaces w
        WHERE w.id = NEW.workspace_id AND w.tenant_id = NEW.tenant_id
    )
    BEGIN
        SELECT RAISE(ABORT, 'invalid schema identity');
    END;
    CREATE TRIGGER schema_body_identity_update BEFORE UPDATE OF tenant_id, workspace_id, name, name_key
    ON schema_bodies
    WHEN NEW.tenant_id IS NOT OLD.tenant_id OR NEW.workspace_id IS NOT OLD.workspace_id
        OR NEW.name IS NOT OLD.name OR NEW.name_key IS NOT OLD.name_key
    BEGIN
        SELECT RAISE(ABORT, 'schema identity is immutable');
    END;";
