//! Gives each workspace's schema a stable identity across its versions.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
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
                    .col(ColumnDef::new(Alias::new("active_version")).integer())
                    .col(
                        helpers::json_col(manager, Alias::new("resource_tags"))
                            .not_null()
                            .default("{}"),
                    )
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_schema_bodies_workspace_id")
                            .from(Alias::new("schema_bodies"), Alias::new("workspace_id"))
                            .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;

        // The active row supplies the ID; an archived-only workspace keeps its newest row's ID.
        manager.get_connection().execute_unprepared(
            "INSERT INTO schema_bodies (id, workspace_id, active_version)
             SELECT id, workspace_id, CASE WHEN status = 'active' THEN version END
             FROM (
                 SELECT id, workspace_id, version, status,
                        ROW_NUMBER() OVER (
                            PARTITION BY workspace_id
                            ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, version DESC, id DESC
                        ) AS choice
                 FROM schema_schemas
             ) AS versions
             WHERE choice = 1",
        ).await?;

        backfill_schema_references(manager).await?;
        // Undo history may outlive its schema. Preserve an unresolved legacy ID for diagnosis
        // without letting it resolve to a body that happens to have the same UUID.
        manager.get_connection().execute_unprepared(
            "ALTER TABLE entity_snapshots RENAME COLUMN schema_id TO unresolved_schema_id;
             ALTER TABLE entity_snapshots ALTER COLUMN unresolved_schema_id DROP NOT NULL;
             UPDATE entity_snapshots SET unresolved_schema_id = NULL WHERE schema_body_id IS NOT NULL;
             ALTER TABLE entity_snapshots RENAME COLUMN schema_body_id TO schema_id;",
        ).await?;
        backfill_fork_references(manager).await?;
        constrain_entity_schema_reference(manager).await?;

        helpers::enable_rls_with_policy(
            manager,
            "schema_bodies",
            "workspace_isolation",
            "workspace_id",
            "app.current_workspace",
            true,
        )
        .await?;
        helpers::pg_only(manager,
            "CREATE POLICY authorized_workspace_list ON schema_bodies FOR SELECT TO yorishiro_app
             USING (workspace_id = ANY(NULLIF(current_setting('app.workspace_list', true), '')::uuid[])
             AND EXISTS (SELECT 1 FROM workspace_workspaces w WHERE w.id = schema_bodies.workspace_id
                  AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));
             GRANT UPDATE (schema_body_id, schema_version) ON workspace_workspaces TO yorishiro_app;",
        ).await?;
        helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", "schema_bodies").await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping schema bodies would lose resource tags".into(),
        ))
    }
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

async fn backfill_schema_references(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for table in [
        "schema_schemas",
        "workspace_workspaces",
        "entity_entities",
        "entity_snapshots",
    ] {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(table))
                    .add_column(helpers::uuid_col(manager, Alias::new("schema_body_id")))
                    .to_owned(),
            )
            .await?;
    }
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new("workspace_workspaces"))
                .add_column(ColumnDef::new(Alias::new("schema_version")).integer())
                .to_owned(),
        )
        .await?;

    // Keep the legacy columns until their foreign keys and all callers can switch together.
    // In particular, a workspace may still point at its original version rather than the active one.
    manager
        .get_connection()
        .execute_unprepared(
            "UPDATE schema_schemas AS version
         SET schema_body_id = body.id
         FROM schema_bodies AS body
         WHERE body.workspace_id = version.workspace_id;
         UPDATE workspace_workspaces AS workspace
         SET schema_body_id = version.schema_body_id, schema_version = version.version
         FROM schema_schemas AS version
         WHERE version.id = workspace.schema_id AND version.workspace_id = workspace.id;
         UPDATE entity_entities AS entity
         SET schema_body_id = version.schema_body_id
         FROM schema_schemas AS version
         WHERE version.id = entity.schema_id AND version.workspace_id = entity.workspace_id
           AND version.version = entity.schema_version;
         UPDATE entity_snapshots AS snapshot
         SET schema_body_id = version.schema_body_id
         FROM schema_schemas AS version
         WHERE version.id = snapshot.schema_id AND version.workspace_id = snapshot.workspace_id
           AND version.version = snapshot.schema_version;",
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

    // Fork heads are immutable during ordinary use. Only this transaction can populate the new columns.
    helpers::pg_only(
        manager,
        "ALTER TABLE workspace_schema_fork_heads DISABLE TRIGGER workspace_schema_fork_heads_integrity;",
    )
    .await?;
    helpers::sqlite_only(
        manager,
        "DROP TRIGGER workspace_schema_fork_heads_integrity_update;",
    )
    .await?;
    manager
        .get_connection()
        .execute_unprepared(
            "UPDATE workspace_schema_forks AS fork
         SET source_schema_body_id = source.schema_body_id,
             fork_schema_body_id = destination.schema_body_id,
             fork_schema_version = destination.version
         FROM schema_schemas AS source, schema_schemas AS destination
         WHERE source.id = fork.source_schema_id AND destination.id = fork.fork_schema_id;
         UPDATE workspace_schema_fork_heads AS head
         SET schema_body_id = version.schema_body_id, schema_version = version.version
         FROM schema_schemas AS version
         WHERE version.id = head.schema_id;",
        )
        .await?;
    helpers::pg_only(
        manager,
        "ALTER TABLE workspace_schema_fork_heads ENABLE TRIGGER workspace_schema_fork_heads_integrity;",
    )
    .await?;
    helpers::sqlite_only(
        manager,
        "CREATE TRIGGER workspace_schema_fork_heads_integrity_update
         BEFORE UPDATE ON workspace_schema_fork_heads
         BEGIN
           SELECT RAISE(ABORT, 'workspace_schema_fork_heads rows are immutable');
         END;",
    )
    .await
}
