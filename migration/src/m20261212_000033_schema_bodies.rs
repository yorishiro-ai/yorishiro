//! Gives each workspace's schema a stable identity across its versions.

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
        backfill_fork_references(manager).await?;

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
                 AND w.tenant_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid));",
        ).await?;
        helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", "schema_bodies").await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "dropping schema bodies would lose resource tags".into(),
        ))
    }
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
