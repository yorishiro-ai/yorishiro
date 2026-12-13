//! Gives workspaces and their schemas immutable names, and splits each schema into a body and its versions.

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
        name_workspaces(manager).await?;
        // Foreign keys enforce fork integrity from here on; the release's triggers would also block the backfill below.
        drop_fork_triggers(manager).await?;
        manager
            .get_connection()
            .execute_unprepared(
                "UPDATE schema_schemas AS s SET status = 'archived'
                 WHERE s.status = 'active' AND EXISTS (
                     SELECT 1 FROM schema_schemas newer
                     WHERE newer.workspace_id = s.workspace_id AND newer.status = 'active'
                       AND (newer.version, newer.id) > (s.version, s.id)
                 )",
            )
            .await?;
        create_bodies(manager).await?;
        plan_version_renumbering(manager).await?;
        backfill_schema_references(manager).await?;
        // Undo history may outlive its schema. Preserve an unresolved legacy ID for diagnosis
        // without letting it resolve to a body that happens to have the same UUID.
        manager
            .get_connection()
            .execute_unprepared(
                "ALTER TABLE entity_snapshots RENAME COLUMN schema_id TO unresolved_schema_id;
                 ALTER TABLE entity_snapshots ALTER COLUMN unresolved_schema_id DROP NOT NULL;
                 UPDATE entity_snapshots SET unresolved_schema_id = NULL WHERE schema_body_id IS NOT NULL;
                 ALTER TABLE entity_snapshots RENAME COLUMN schema_body_id TO schema_id;",
            )
            .await?;
        backfill_fork_references(manager).await?;
        apply_version_renumbering(manager).await?;
        constrain_entity_schema_reference(manager).await?;
        grant_bodies(manager).await?;
        rebuild_forks(manager).await?;
        constrain_version_ownership(manager).await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping resource names and schema bodies would lose identities and tags".into(),
        ))
    }
}

fn id_hex(manager: &SchemaManager<'_>) -> &'static str {
    helpers::by_backend(
        manager,
        "replace(CAST(id AS text), '-', '')",
        "lower(hex(id))",
    )
}

async fn name_workspaces(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let table = Alias::new("workspace_workspaces");
    // SQLite requires a default when adding NOT NULL columns to an existing table.
    for column in ["name", "name_key"] {
        manager
            .alter_table(
                Table::alter()
                    .table(table.clone())
                    .add_column(
                        ColumnDef::new(Alias::new(column))
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .to_owned(),
            )
            .await?;
    }
    // Derive names from the UUID so repeated or invalid display tags cannot collide.
    let id_hex = id_hex(manager);
    manager
        .get_connection()
        .execute_unprepared(&format!(
            "UPDATE workspace_workspaces
             SET name = 'workspace-' || {id_hex}, name_key = 'workspace-' || {id_hex}"
        ))
        .await?;
    helpers::pg_only(
        manager,
        "ALTER TABLE workspace_workspaces
         ALTER COLUMN name DROP DEFAULT, ALTER COLUMN name_key DROP DEFAULT",
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("uq_workspace_workspaces_tenant_id_name_key")
                .table(table)
                .col(Alias::new("tenant_id"))
                .col(Alias::new("name_key"))
                .unique()
                .to_owned(),
        )
        .await
}

async fn drop_fork_triggers(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    helpers::pg_only(
        manager,
        "DROP TRIGGER workspace_schema_forks_integrity ON workspace_schema_forks;
         DROP FUNCTION check_workspace_schema_fork_integrity();
         DROP TRIGGER workspace_schema_fork_heads_integrity ON workspace_schema_fork_heads;
         DROP FUNCTION check_workspace_schema_fork_head_integrity();",
    )
    .await?;
    helpers::sqlite_only(
        manager,
        "DROP TRIGGER workspace_schema_forks_integrity_insert;
         DROP TRIGGER workspace_schema_forks_integrity_update;
         DROP TRIGGER workspace_schema_fork_heads_integrity_insert;
         DROP TRIGGER workspace_schema_fork_heads_integrity_update;",
    )
    .await
}

async fn create_bodies(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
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
                .col(
                    helpers::json_col(manager, Alias::new("resource_tags"))
                        .not_null()
                        .default("{}"),
                )
                .col(
                    ColumnDef::new(Alias::new("last_issued_version"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .col(helpers::uuid_col(manager, Alias::new("tenant_id")).not_null())
                .col(ColumnDef::new(Alias::new("name")).text().not_null())
                .col(ColumnDef::new(Alias::new("name_key")).text().not_null())
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_schema_bodies_workspace_id")
                        .from(Alias::new("schema_bodies"), Alias::new("workspace_id"))
                        .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .index(
                    Index::create()
                        .name("schema_bodies_workspace_body_key")
                        .unique()
                        .col(Alias::new("workspace_id"))
                        .col(Alias::new("id")),
                )
                .index(
                    Index::create()
                        .name("uq_schema_bodies_tenant_id_name_key")
                        .unique()
                        .col(Alias::new("tenant_id"))
                        .col(Alias::new("name_key")),
                )
                .to_owned(),
        )
        .await?;

    // The active row supplies the ID; an archived-only workspace keeps its newest row's ID.
    // The counter starts at the highest version, so a deleted version's number is never reused.
    let id_hex = id_hex(manager);
    manager
        .get_connection()
        .execute_unprepared(&format!(
            "INSERT INTO schema_bodies (id, workspace_id, last_issued_version, tenant_id, name, name_key)
             SELECT id, workspace_id, last_issued, tenant_id, 'schema-' || {id_hex}, 'schema-' || {id_hex}
             FROM (
                 SELECT s.id, s.workspace_id, w.tenant_id,
                        MAX(s.version) OVER (PARTITION BY s.workspace_id) AS last_issued,
                        ROW_NUMBER() OVER (
                            PARTITION BY s.workspace_id
                            ORDER BY CASE WHEN s.status = 'active' THEN 0 ELSE 1 END, s.version DESC, s.id DESC
                        ) AS choice
                 FROM schema_schemas AS s
                 JOIN workspace_workspaces AS w ON w.id = s.workspace_id
             ) AS versions
             WHERE choice = 1"
        ))
        .await?;
    Ok(())
}

async fn grant_bodies(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    helpers::enable_rls_with_policy(
        manager,
        "schema_bodies",
        "workspace_isolation",
        "workspace_id",
        "app.current_workspace",
        true,
    )
    .await?;
    helpers::pg_only(
        manager,
        "CREATE POLICY authorized_workspace_list ON schema_bodies FOR SELECT TO yorishiro_app
         USING (workspace_id = ANY(NULLIF(current_setting('app.workspace_list', true), '')::uuid[])
         AND EXISTS (SELECT 1 FROM workspace_workspaces w WHERE w.id = schema_bodies.workspace_id
              AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));",
    )
    .await?;
    helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", "schema_bodies").await
}

async fn plan_version_renumbering(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // Older releases issue version numbers per definition name, so only the colliding rows need new numbers.
    // Keep the active row's number when possible and allocate replacements above the old counter.
    manager
        .get_connection()
        .execute_unprepared(
            "ALTER TABLE schema_schemas ADD COLUMN renumbered_version INTEGER
             CHECK (renumbered_version <= 2147483647);
             WITH ranked AS (
                 SELECT id, workspace_id, version, created_at,
                        ROW_NUMBER() OVER (
                            PARTITION BY workspace_id, version
                            ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, created_at, id
                        ) AS choice
                 FROM schema_schemas
             ), replacements AS (
                 SELECT ranked.id, body.last_issued_version + ROW_NUMBER() OVER (
                     PARTITION BY ranked.workspace_id ORDER BY ranked.version, ranked.created_at, ranked.id
                 ) AS next_version
                 FROM ranked JOIN schema_bodies AS body ON body.workspace_id = ranked.workspace_id
                 WHERE ranked.choice > 1
             )
             UPDATE schema_schemas AS version SET renumbered_version = replacements.next_version
             FROM replacements WHERE version.id = replacements.id;",
        )
        .await?;
    Ok(())
}

async fn backfill_schema_references(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for table in ["schema_schemas", "entity_entities", "entity_snapshots"] {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(table))
                    .add_column(helpers::uuid_col(manager, Alias::new("schema_body_id")))
                    .to_owned(),
            )
            .await?;
    }

    // Keep the legacy columns until their foreign keys and all callers can switch together.
    manager
        .get_connection()
        .execute_unprepared(
            "UPDATE schema_schemas AS version
         SET schema_body_id = body.id
         FROM schema_bodies AS body
          WHERE body.workspace_id = version.workspace_id;
          UPDATE entity_entities AS entity
          SET schema_body_id = version.schema_body_id,
              schema_version = COALESCE(version.renumbered_version, version.version)
         FROM schema_schemas AS version
         WHERE version.id = entity.schema_id AND version.workspace_id = entity.workspace_id
           AND version.version = entity.schema_version;
          UPDATE entity_snapshots AS snapshot
          SET schema_body_id = version.schema_body_id,
              schema_version = COALESCE(version.renumbered_version, version.version)
         FROM schema_schemas AS version
         WHERE version.id = snapshot.schema_id AND version.workspace_id = snapshot.workspace_id
           AND version.version = snapshot.schema_version;",
        )
        .await?;
    Ok(())
}

async fn backfill_fork_references(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for (table, body_id, missing_version) in [
        ("workspace_schema_forks", "source_schema_body_id", None),
        (
            "workspace_schema_forks",
            "fork_schema_body_id",
            Some("fork_schema_version"),
        ),
        (
            "workspace_schema_fork_heads",
            "schema_body_id",
            Some("schema_version"),
        ),
    ] {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(table))
                    .add_column(helpers::uuid_col(manager, Alias::new(body_id)))
                    .to_owned(),
            )
            .await?;
        if let Some(version) = missing_version {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .add_column(ColumnDef::new(Alias::new(version)).integer())
                        .to_owned(),
                )
                .await?;
        }
    }

    manager
        .get_connection()
        .execute_unprepared(
            "UPDATE workspace_schema_forks AS fork
         SET source_schema_body_id = source.schema_body_id,
             source_schema_version = COALESCE(source.renumbered_version, source.version),
             fork_schema_body_id = destination.schema_body_id,
             fork_schema_version = COALESCE(destination.renumbered_version, destination.version)
         FROM schema_schemas AS source, schema_schemas AS destination
         WHERE source.id = fork.source_schema_id AND destination.id = fork.fork_schema_id;
          UPDATE workspace_schema_fork_heads AS head
          SET schema_body_id = version.schema_body_id,
              schema_version = COALESCE(version.renumbered_version, version.version)
         FROM schema_schemas AS version
         WHERE version.id = head.schema_id;",
        )
        .await?;
    Ok(())
}

async fn apply_version_renumbering(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .get_connection()
        .execute_unprepared(
            "UPDATE schema_bodies AS body SET last_issued_version = replacements.highest
             FROM (
                 SELECT schema_body_id, MAX(renumbered_version) AS highest
                 FROM schema_schemas WHERE renumbered_version IS NOT NULL GROUP BY schema_body_id
             ) AS replacements WHERE body.id = replacements.schema_body_id;
             UPDATE schema_schemas SET version = renumbered_version WHERE renumbered_version IS NOT NULL;
             ALTER TABLE schema_schemas DROP COLUMN renumbered_version;",
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .name("schema_schemas_body_version_key")
                .table(Alias::new("schema_schemas"))
                .col(Alias::new("schema_body_id"))
                .col(Alias::new("version"))
                .unique()
                .to_owned(),
        )
        .await
}

async fn constrain_entity_schema_reference(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    // Include the workspace so a valid version from another workspace cannot be substituted.
    let db = manager.get_connection();
    if manager.get_database_backend() == DbBackend::Postgres {
        return helpers::pg_only(
            manager,
            "ALTER TABLE schema_schemas ADD CONSTRAINT schema_schemas_workspace_body_version_key
             UNIQUE (workspace_id, schema_body_id, version);
             ALTER TABLE entity_entities
             DROP COLUMN schema_id,
             ALTER COLUMN schema_body_id SET NOT NULL,
             ADD CONSTRAINT fk_entity_entities_schema_body_version
             FOREIGN KEY (workspace_id, schema_body_id, schema_version)
             REFERENCES schema_schemas (workspace_id, schema_body_id, version);
             ALTER TABLE entity_entities RENAME COLUMN schema_body_id TO schema_id;",
        )
        .await;
    }

    // SQLite cannot add a composite foreign key with ALTER TABLE.
    // Keep the dependent rows that DROP TABLE would cascade before restoring them under their original constraints.
    db.execute_unprepared(
        "CREATE UNIQUE INDEX schema_schemas_workspace_body_version_key
             ON schema_schemas (workspace_id, schema_body_id, version);
         CREATE TEMP TABLE saved_schema_entity_relations AS SELECT * FROM entity_relations;
         CREATE TEMP TABLE saved_schema_entity_embeddings AS SELECT * FROM entity_embeddings;
         CREATE TEMP TABLE saved_schema_compute_results AS SELECT * FROM compute_chunk_results;
         CREATE TABLE entity_entities_rebuilt (
             id BLOB NOT NULL PRIMARY KEY,
             embedding_sync_token TEXT NOT NULL,
             workspace_id BLOB NOT NULL REFERENCES workspace_workspaces(id) ON DELETE CASCADE,
             schema_version INTEGER NOT NULL,
             entity_type TEXT NOT NULL,
             data TEXT NOT NULL,
             created_by BLOB REFERENCES user_users(id) ON DELETE SET NULL,
             updated_by BLOB REFERENCES user_users(id) ON DELETE SET NULL,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             embedding_result_token TEXT,
             embedding_result_revision INTEGER,
             embedding_result_failed BOOLEAN,
             schema_body_id BLOB NOT NULL,
             FOREIGN KEY (workspace_id, schema_body_id, schema_version)
                 REFERENCES schema_schemas (workspace_id, schema_body_id, version)
         );
         INSERT INTO entity_entities_rebuilt (
             id, embedding_sync_token, workspace_id, schema_version, entity_type, data,
             created_by, updated_by, created_at, updated_at, embedding_result_token,
             embedding_result_revision, embedding_result_failed, schema_body_id
         )
         SELECT id, embedding_sync_token, workspace_id, schema_version, entity_type, data,
                created_by, updated_by, created_at, updated_at, embedding_result_token,
                embedding_result_revision, embedding_result_failed, schema_body_id
         FROM entity_entities;
         DROP TABLE entity_entities;
         ALTER TABLE entity_entities_rebuilt RENAME TO entity_entities;
         ALTER TABLE entity_entities RENAME COLUMN schema_body_id TO schema_id;
         CREATE INDEX entity_entities_workspace_type_idx
             ON entity_entities (workspace_id, entity_type, created_at);
         CREATE INDEX entity_entities_embedding_failures_idx
             ON entity_entities (workspace_id, embedding_result_revision)
             WHERE embedding_result_failed = TRUE;
         INSERT INTO entity_relations SELECT * FROM saved_schema_entity_relations;
         INSERT INTO entity_embeddings SELECT * FROM saved_schema_entity_embeddings;
         INSERT INTO compute_chunk_results SELECT * FROM saved_schema_compute_results;
         DROP TABLE saved_schema_entity_relations;
         DROP TABLE saved_schema_entity_embeddings;
         DROP TABLE saved_schema_compute_results;",
    )
    .await?;
    Ok(())
}

async fn constrain_version_ownership(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    db.execute_unprepared("ALTER TABLE schema_schemas ALTER COLUMN schema_body_id SET NOT NULL")
        .await?;
    let constraint = "CONSTRAINT fk_schema_schemas_body
        FOREIGN KEY (workspace_id, schema_body_id)
        REFERENCES schema_bodies (workspace_id, id) ON DELETE CASCADE";
    if manager.get_database_backend() == DbBackend::Postgres {
        db.execute_unprepared(&format!("ALTER TABLE schema_schemas ADD {constraint}"))
            .await?;
    } else {
        // This adds a table constraint without dropping the version table and its dependent rows.
        db.execute_unprepared("PRAGMA writable_schema = ON").await?;
        let edited = db
            .execute_unprepared(&format!(
                "UPDATE sqlite_schema SET sql = substr(rtrim(sql), 1, length(rtrim(sql)) - 1)
                 || ', {constraint})'
             WHERE type = 'table' AND name = 'schema_schemas' AND substr(rtrim(sql), -1) = ')'",
            ))
            .await;
        db.execute_unprepared("PRAGMA writable_schema = RESET")
            .await?;
        if edited?.rows_affected() != 1
            || db
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "PRAGMA foreign_key_check",
                ))
                .await?
                .is_some()
        {
            return Err(DbErr::Migration("invalid schema version ownership".into()));
        }
    }
    // On SQLite this also advances the schema cookie after the in-place constraint edit.
    db.execute_unprepared(
        "CREATE UNIQUE INDEX schema_schemas_one_active_version
         ON schema_schemas (workspace_id) WHERE status = 'active'",
    )
    .await?;
    Ok(())
}

async fn rebuild_forks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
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
    db.execute_unprepared("ALTER TABLE workspace_workspaces DROP COLUMN schema_id")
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

const POSTGRES_FORKS: &str = "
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
        source_schema_version INTEGER NOT NULL,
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
    CREATE INDEX workspace_schema_fork_heads_workspace_idx ON workspace_schema_fork_heads (workspace_id);";

const INDEXES: &str = "
    CREATE INDEX workspace_schema_forks_source_schema_idx
        ON workspace_schema_forks (source_schema_body_id, source_schema_version);
    CREATE INDEX workspace_schema_forks_fork_schema_idx
        ON workspace_schema_forks (fork_schema_body_id, fork_schema_version);
    CREATE UNIQUE INDEX workspace_schema_forks_workspace_source_version_key
        ON workspace_schema_forks (workspace_id, source_workspace_id, source_schema_body_id, source_schema_version);
    CREATE UNIQUE INDEX workspace_schema_fork_heads_fork_schema_key
        ON workspace_schema_fork_heads (fork_id, schema_body_id, schema_version);";
