//! Removes the first-version workspace pointer and constrains exact fork references.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::{DbBackend, Statement};

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        if manager.get_database_backend() == DbBackend::Sqlite {
            // Removing only this constraint in place avoids cascading through every workspace-owned table.
            // Match the definition produced by the published migration and force SQLite to reparse it.
            db.execute_unprepared("PRAGMA writable_schema = ON").await?;
            let edited = db
                .execute_unprepared(
                    r#"UPDATE sqlite_schema SET sql = replace(sql,
                    ', FOREIGN KEY ("schema_id") REFERENCES "schema_schemas" ("id")', '')
                    WHERE name = 'workspace_workspaces' AND instr(sql,
                    ', FOREIGN KEY ("schema_id") REFERENCES "schema_schemas" ("id")') > 0"#,
                )
                .await;
            db.execute_unprepared("PRAGMA writable_schema = RESET")
                .await?;
            if edited?.rows_affected() != 1 {
                return Err(DbErr::Migration(
                    "workspace schema foreign key definition changed".into(),
                ));
            }
        }
        db.execute_unprepared(
            "ALTER TABLE workspace_workspaces DROP COLUMN schema_id;
             ALTER TABLE workspace_workspaces DROP COLUMN schema_body_id;
             ALTER TABLE workspace_workspaces DROP COLUMN schema_version;",
        )
        .await?;
        if manager.get_database_backend() == DbBackend::Postgres {
            db.execute_unprepared(POSTGRES_FORKS).await?;
        } else {
            db.execute_unprepared(SQLITE_FORKS).await?;
            if db
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "PRAGMA foreign_key_check",
                ))
                .await?
                .is_some()
            {
                return Err(DbErr::Migration(
                    "schema reference migration left a foreign key violation".into(),
                ));
            }
        }
        db.execute_unprepared(INDEXES).await?;
        Ok(())
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "first-version workspace pointers have been removed".into(),
        ))
    }
}

const POSTGRES_FORKS: &str = "
    DROP TRIGGER workspace_schema_forks_integrity ON workspace_schema_forks;
    DROP FUNCTION check_workspace_schema_fork_integrity();
    DROP TRIGGER workspace_schema_fork_heads_integrity ON workspace_schema_fork_heads;
    DROP FUNCTION check_workspace_schema_fork_head_integrity();
    DROP INDEX workspace_schema_forks_workspace_source_name_key;
    DROP INDEX workspace_schema_forks_source_schema_idx;
    DROP INDEX workspace_schema_forks_fork_schema_idx;
    DROP INDEX workspace_schema_fork_heads_fork_schema_key;

    ALTER TABLE workspace_workspaces ADD UNIQUE (id, tenant_id);
    ALTER TABLE schema_schemas ADD UNIQUE (workspace_id, tenant_id, schema_body_id, version);
    ALTER TABLE workspace_schema_forks
        DROP COLUMN source_schema_id, DROP COLUMN fork_schema_id,
        ALTER COLUMN source_schema_body_id SET NOT NULL,
        ALTER COLUMN fork_schema_body_id SET NOT NULL,
        ALTER COLUMN fork_schema_version SET NOT NULL,
        ADD UNIQUE (id, workspace_id, tenant_id),
        ADD FOREIGN KEY (source_workspace_id, tenant_id) REFERENCES workspace_workspaces (id, tenant_id),
        ADD FOREIGN KEY (workspace_id, tenant_id) REFERENCES workspace_workspaces (id, tenant_id),
        ADD FOREIGN KEY (source_workspace_id, tenant_id, source_schema_body_id, source_schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT,
        ADD FOREIGN KEY (workspace_id, tenant_id, fork_schema_body_id, fork_schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT;
    ALTER TABLE workspace_schema_fork_heads
        DROP COLUMN schema_id,
        ALTER COLUMN schema_body_id SET NOT NULL,
        ALTER COLUMN schema_version SET NOT NULL,
        DROP CONSTRAINT fk_workspace_schema_fork_heads_fork_id,
        ADD FOREIGN KEY (fork_id, workspace_id, tenant_id)
            REFERENCES workspace_schema_forks (id, workspace_id, tenant_id) ON DELETE CASCADE,
        ADD FOREIGN KEY (workspace_id, tenant_id, schema_body_id, schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT;
    CREATE FUNCTION reject_workspace_schema_fork_head_update() RETURNS trigger
        LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
    BEGIN
        RAISE EXCEPTION 'workspace_schema_fork_heads rows are immutable' USING ERRCODE = '23514';
    END;
    $$;
    CREATE TRIGGER workspace_schema_fork_heads_integrity BEFORE UPDATE ON workspace_schema_fork_heads
        FOR EACH ROW EXECUTE FUNCTION reject_workspace_schema_fork_head_update();

    CREATE FUNCTION workspace_schema_fork_source_version(uuid, uuid, uuid, integer)
        RETURNS SETOF schema_schemas
        LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
        SELECT s.* FROM schema_schemas s
        WHERE s.tenant_id = $1
          AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid
          AND (s.workspace_id, s.schema_body_id, s.version) = ($2, $3, $4);
    $$;
    REVOKE ALL ON FUNCTION workspace_schema_fork_source_version(uuid, uuid, uuid, integer) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION workspace_schema_fork_source_version(uuid, uuid, uuid, integer) TO yorishiro_app;

    CREATE OR REPLACE FUNCTION schema_fork_reference_counts(p_schema_id uuid)
        RETURNS TABLE(forks bigint, fork_heads bigint)
        LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
        SELECT
            (SELECT count(*) FROM workspace_schema_forks f WHERE f.tenant_id = s.tenant_id AND (
                (f.source_workspace_id, f.source_schema_body_id, f.source_schema_version) =
                    (s.workspace_id, s.schema_body_id, s.version) OR
                (f.workspace_id, f.fork_schema_body_id, f.fork_schema_version) =
                    (s.workspace_id, s.schema_body_id, s.version))),
            (SELECT count(*) FROM workspace_schema_fork_heads h WHERE h.tenant_id = s.tenant_id AND
                (h.workspace_id, h.schema_body_id, h.schema_version) = (s.workspace_id, s.schema_body_id, s.version))
        FROM schema_schemas s WHERE s.id = p_schema_id
            AND s.workspace_id = NULLIF(current_setting('app.current_workspace', true), '')::uuid
            AND s.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid;
    $$;";

const SQLITE_FORKS: &str = "
    CREATE UNIQUE INDEX workspace_workspaces_id_tenant_key ON workspace_workspaces (id, tenant_id);
    CREATE UNIQUE INDEX schema_schemas_workspace_tenant_body_version_key
        ON schema_schemas (workspace_id, tenant_id, schema_body_id, version);
    CREATE TEMP TABLE migrating_forks AS SELECT
        id, tenant_id, workspace_id, source_workspace_id, source_schema_body_id, source_schema_version,
        source_schema_name, fork_schema_body_id, fork_schema_version, customized, created_at, updated_at
        FROM workspace_schema_forks;
    CREATE TEMP TABLE migrating_fork_heads AS SELECT
        id, tenant_id, workspace_id, fork_id, schema_body_id, schema_version, created_at
        FROM workspace_schema_fork_heads;
    DROP TABLE workspace_schema_fork_heads;
    DROP TABLE workspace_schema_forks;
    CREATE TABLE workspace_schema_forks (
        id BLOB NOT NULL PRIMARY KEY,
        tenant_id BLOB NOT NULL REFERENCES tenant_tenants(id) ON DELETE CASCADE,
        workspace_id BLOB NOT NULL REFERENCES workspace_workspaces(id) ON DELETE CASCADE,
        source_workspace_id BLOB NOT NULL REFERENCES workspace_workspaces(id) ON DELETE RESTRICT,
        source_schema_body_id BLOB NOT NULL,
        source_schema_version INTEGER NOT NULL CHECK (source_schema_version > 0),
        source_schema_name TEXT NOT NULL,
        fork_schema_body_id BLOB NOT NULL,
        fork_schema_version INTEGER NOT NULL,
        customized BOOLEAN NOT NULL DEFAULT FALSE,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (id, workspace_id, tenant_id),
        FOREIGN KEY (source_workspace_id, tenant_id) REFERENCES workspace_workspaces (id, tenant_id),
        FOREIGN KEY (workspace_id, tenant_id) REFERENCES workspace_workspaces (id, tenant_id),
        FOREIGN KEY (source_workspace_id, tenant_id, source_schema_body_id, source_schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT,
        FOREIGN KEY (workspace_id, tenant_id, fork_schema_body_id, fork_schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT
    );
    CREATE TABLE workspace_schema_fork_heads (
        id BLOB NOT NULL PRIMARY KEY,
        tenant_id BLOB NOT NULL,
        workspace_id BLOB NOT NULL,
        fork_id BLOB NOT NULL,
        schema_body_id BLOB NOT NULL,
        schema_version INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        FOREIGN KEY (fork_id, workspace_id, tenant_id)
            REFERENCES workspace_schema_forks (id, workspace_id, tenant_id) ON DELETE CASCADE,
        FOREIGN KEY (workspace_id, tenant_id, schema_body_id, schema_version)
            REFERENCES schema_schemas (workspace_id, tenant_id, schema_body_id, version) ON DELETE RESTRICT
    );
    INSERT INTO workspace_schema_forks SELECT * FROM migrating_forks;
    INSERT INTO workspace_schema_fork_heads SELECT * FROM migrating_fork_heads;
    DROP TABLE migrating_forks;
    DROP TABLE migrating_fork_heads;
    CREATE INDEX workspace_schema_fork_heads_workspace_idx ON workspace_schema_fork_heads (workspace_id);
    CREATE TRIGGER workspace_schema_fork_heads_integrity_update BEFORE UPDATE ON workspace_schema_fork_heads
    BEGIN SELECT RAISE(ABORT, 'workspace_schema_fork_heads rows are immutable'); END;";

const INDEXES: &str = "
    CREATE INDEX workspace_schema_forks_source_schema_idx
        ON workspace_schema_forks (source_schema_body_id, source_schema_version);
    CREATE INDEX workspace_schema_forks_fork_schema_idx
        ON workspace_schema_forks (fork_schema_body_id, fork_schema_version);
    CREATE UNIQUE INDEX workspace_schema_forks_workspace_source_version_key
        ON workspace_schema_forks (workspace_id, source_workspace_id, source_schema_body_id, source_schema_version);
    CREATE UNIQUE INDEX workspace_schema_fork_heads_fork_schema_key
        ON workspace_schema_fork_heads (fork_id, schema_body_id, schema_version);";
