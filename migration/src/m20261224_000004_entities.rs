//! Baseline: entities, their relations, history, preferences, reference counts and vectors.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{
    big_integer, big_integer_null, boolean_null, date_null, integer, integer_null, text, text_null,
};
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers::{
    self, CRUD, by_backend, created_at, grant, json_col, references, tenant_rls, timestamps,
    ts_tz_col, uuid_col, uuid_pk, workspace_list_policy, workspace_rls,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(entities(manager)).await?;
        Box::pin(relations(manager)).await?;
        Box::pin(history(manager)).await?;
        Box::pin(preferences_and_counts(manager)).await?;
        Box::pin(embeddings(manager)).await
    }
}

async fn isolate(manager: &SchemaManager<'_>, table: &str, lenient: bool) -> Result<(), DbErr> {
    workspace_rls(manager, table, lenient).await?;
    grant(manager, CRUD, table).await
}

fn workspace_key(table: &'static str) -> ForeignKeyCreateStatement {
    references(
        table,
        "workspace_id",
        "workspace_workspaces",
        ForeignKeyAction::Cascade,
    )
}

fn entity_key(table: &'static str, column: &'static str) -> ForeignKeyCreateStatement {
    references(table, column, "entity_entities", ForeignKeyAction::Cascade)
}

async fn entities(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("entity_entities")
                .col(uuid_pk(manager))
                .col(text("embedding_sync_token"))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(integer("schema_version"))
                .col(text("entity_type"))
                .col(json_col(manager, "data").not_null())
                .col(uuid_col(manager, "created_by"))
                .col(uuid_col(manager, "updated_by"))
                .col(created)
                .col(updated)
                .col(text_null("embedding_result_token"))
                .col(big_integer_null("embedding_result_revision"))
                .col(boolean_null("embedding_result_failed"))
                // Renamed below: PostgreSQL keeps the first name on the NOT NULL constraint of deployed databases.
                .col(uuid_col(manager, "schema_body_id").not_null())
                .col(integer("version").default(1))
                .col(ts_tz_col(manager, "deleted_at"))
                .col(json_col(manager, "provenance"))
                .col(text_null("embedding_result_error"))
                .col(ts_tz_col(manager, "embedding_result_failed_at"))
                .col(ts_tz_col(manager, "stale_basis"))
                .foreign_key(&mut workspace_key("entity_entities"))
                .foreign_key(&mut references(
                    "entity_entities",
                    "created_by",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .foreign_key(&mut references(
                    "entity_entities",
                    "updated_by",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_entities_schema_body_version")
                        .from_tbl("entity_entities")
                        .from_col("workspace_id")
                        .from_col("schema_body_id")
                        .from_col("schema_version")
                        .to_tbl("schema_schemas")
                        .to_col("workspace_id")
                        .to_col("schema_body_id")
                        .to_col("version"),
                )
                .to_owned(),
        )
        .await?;
    manager
        .alter_table(
            Table::alter()
                .table("entity_entities")
                .rename_column("schema_body_id", "schema_id")
                .to_owned(),
        )
        .await?;

    helpers::index(
        manager,
        "entity_entities_workspace_type_idx",
        "entity_entities",
        &["workspace_id", "entity_type", "created_at"],
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("entity_entities_embedding_failures_idx")
                .table("entity_entities")
                .col("workspace_id")
                .col("embedding_result_revision")
                .and_where(Expr::col("embedding_result_failed").eq(true))
                .to_owned(),
        )
        .await?;
    if manager.get_database_backend() == DbBackend::Postgres {
        manager
            .create_index(
                Index::create()
                    .name("entities_data_gin")
                    .table("entity_entities")
                    .full_text()
                    .col(IndexColumn::from("data").with_operator_class("jsonb_path_ops"))
                    .to_owned(),
            )
            .await?;
    }
    isolate(manager, "entity_entities", false).await?;
    workspace_list_policy(manager, "entity_entities").await
}

async fn relations(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("entity_relations")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(uuid_col(manager, "source_id").not_null())
                .col(uuid_col(manager, "target_id").not_null())
                .col(text("relation_type"))
                .col(
                    json_col(manager, "properties")
                        .not_null()
                        .default(Expr::cust("'{}'")),
                )
                .col(text("status").default("active"))
                .col(created_at(manager))
                .col(integer_null("reference_version"))
                .col(ts_tz_col(manager, "reference_updated_at"))
                .col(ts_tz_col(manager, "referenced_at"))
                .col(uuid_col(manager, "verified_by"))
                .col(text_null("verification_method"))
                .col(ts_tz_col(manager, "verified_at"))
                .col(date_null("doubt_after"))
                .col(text_null("demotion_reason"))
                .col(ts_tz_col(manager, "demoted_at"))
                .col(ts_tz_col(manager, "reference_basis"))
                .foreign_key(&mut workspace_key("entity_relations"))
                .foreign_key(&mut entity_key("entity_relations", "source_id"))
                .foreign_key(&mut entity_key("entity_relations", "target_id"))
                .index(
                    Index::create()
                        .name("entity_relations_unique")
                        .unique()
                        .col("workspace_id")
                        .col("source_id")
                        .col("target_id")
                        .col("relation_type"),
                )
                .check((
                    "content_relations_status_check",
                    Expr::cust("status IN ('active', 'deprecated', 'archived', 'reference')"),
                ))
                .to_owned(),
        )
        .await?;
    for (name, endpoint) in [
        ("entity_relations_source_idx", "source_id"),
        ("entity_relations_target_idx", "target_id"),
    ] {
        helpers::index(
            manager,
            name,
            "entity_relations",
            &["workspace_id", endpoint, "status"],
        )
        .await?;
    }
    isolate(manager, "entity_relations", false).await?;
    workspace_list_policy(manager, "entity_relations").await
}

/// Undo snapshots and the version history.
async fn history(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table("entity_snapshots")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "job_id").not_null())
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(uuid_col(manager, "entity_id").not_null())
                // Undo history may outlive its schema; this keeps a legacy ID that resolved to no body.
                .col(uuid_col(manager, "unresolved_schema_id"))
                .col(integer("schema_version"))
                .col(json_col(manager, "data").not_null())
                .col(created_at(manager))
                .col(uuid_col(manager, "schema_id"))
                .foreign_key(&mut workspace_key("entity_snapshots"))
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "entity_snapshots_job_idx",
        "entity_snapshots",
        &["workspace_id", "job_id"],
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name("entity_snapshots_entity_idx")
                .table("entity_snapshots")
                .col("workspace_id")
                .col("entity_id")
                .col(("created_at", IndexOrder::Desc))
                .to_owned(),
        )
        .await?;
    isolate(manager, "entity_snapshots", true).await?;

    manager
        .create_table(
            Table::create()
                .table("entity_versions")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(uuid_col(manager, "entity_id").not_null())
                .col(integer("version"))
                .col(uuid_col(manager, "schema_id").not_null())
                .col(integer("schema_version"))
                .col(json_col(manager, "data").not_null())
                .col(uuid_col(manager, "created_by"))
                .col(created_at(manager))
                .foreign_key(&mut workspace_key("entity_versions"))
                .foreign_key(&mut entity_key("entity_versions", "entity_id"))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_entity_versions_schema_version")
                        .from_tbl("entity_versions")
                        .from_col("workspace_id")
                        .from_col("schema_id")
                        .from_col("schema_version")
                        .to_tbl("schema_schemas")
                        .to_col("workspace_id")
                        .to_col("schema_body_id")
                        .to_col("version"),
                )
                .foreign_key(&mut references(
                    "entity_versions",
                    "created_by",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .index(
                    Index::create()
                        .name("entity_versions_unique")
                        .unique()
                        .col("workspace_id")
                        .col("entity_id")
                        .col("version"),
                )
                .to_owned(),
        )
        .await?;
    isolate(manager, "entity_versions", false).await
}

async fn preferences_and_counts(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("entity_column_preferences")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(text("entity_type"))
                .col(
                    json_col(manager, "columns")
                        .not_null()
                        .default(Expr::cust(by_backend(manager, "'[]'::jsonb", "'[]'"))),
                )
                .col(created)
                .col(updated)
                .index(
                    Index::create()
                        .name("entity_column_preferences_workspace_entity_type_key")
                        .unique()
                        .col("workspace_id")
                        .col("entity_type"),
                )
                .foreign_key(&mut workspace_key("entity_column_preferences"))
                .to_owned(),
        )
        .await?;
    isolate(manager, "entity_column_preferences", true).await?;
    workspace_list_policy(manager, "entity_column_preferences").await?;

    // How often a record was returned, opened, used, changed a decision or ignored, per scene and actor.
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table("entity_reference_counts")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(uuid_col(manager, "entity_id").not_null())
                .col(text("scene"))
                .col(text("outcome"))
                .col(uuid_col(manager, "actor_id").not_null())
                .col(big_integer("count").default(0))
                .col(integer_null("last_version"))
                .col(ts_tz_col(manager, "last_at").not_null())
                .col(created)
                .col(updated)
                .index(
                    Index::create()
                        .name("entity_reference_counts_key")
                        .unique()
                        .col("entity_id")
                        .col("scene")
                        .col("outcome")
                        .col("actor_id"),
                )
                .foreign_key(&mut workspace_key("entity_reference_counts"))
                .foreign_key(&mut entity_key("entity_reference_counts", "entity_id"))
                .to_owned(),
        )
        .await?;
    isolate(manager, "entity_reference_counts", false).await
}

/// Creates the extension when the migration role may, and otherwise fails with the missing prerequisite instead of `type "vector" does not exist`.
const ENSURE_PGVECTOR: &str = "DO $$ BEGIN \
    BEGIN CREATE EXTENSION IF NOT EXISTS vector; \
    EXCEPTION WHEN insufficient_privilege OR undefined_file THEN NULL; END; \
    IF NOT EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'vector') THEN \
        RAISE EXCEPTION 'the pgvector extension is missing: install the pgvector package and run CREATE EXTENSION vector as a role that may'; \
    END IF; END $$;";

/// One vector per entity, hash-partitioned by workspace on PostgreSQL.
async fn embeddings(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "entity_embeddings";
    helpers::pg_only(manager, ENSURE_PGVECTOR).await?;
    let embedding = by_backend(
        manager,
        ColumnDef::new("embedding").vector(None).to_owned(),
        ColumnDef::new("embedding").blob().to_owned(),
    );
    let mut table = Table::create()
        .table(TABLE)
        .col(uuid_col(manager, "workspace_id").not_null())
        .col(uuid_col(manager, "entity_id").not_null())
        .col(uuid_col(manager, "tenant_id").not_null())
        .col(embedding)
        .primary_key(Index::create().col("workspace_id").col("entity_id"))
        .foreign_key(
            ForeignKey::create()
                .from(TABLE, "entity_id")
                .to("entity_entities", "id")
                .on_delete(ForeignKeyAction::Cascade),
        )
        .to_owned();
    let postgres = manager.get_database_backend() == DbBackend::Postgres;
    if postgres {
        table.partition_by_hash(["workspace_id"]);
    }
    manager.create_table(table).await?;
    if postgres {
        for remainder in 0..64 {
            manager
                .create_table(
                    Table::create()
                        .table(Alias::new(format!("{TABLE}_p{remainder}")))
                        .partition_of(TABLE)
                        .values_with(64, remainder)
                        .to_owned(),
                )
                .await?;
        }
    }
    // The cascade from `entity_entities` deletes by `entity_id` alone, which the primary key cannot serve.
    helpers::index(
        manager,
        "entity_embeddings_entity_idx",
        TABLE,
        &["entity_id"],
    )
    .await?;
    tenant_rls(manager, TABLE, false).await?;
    // A delete marker keeps its entity row, so its vectors are removed explicitly instead of by cascade.
    grant(manager, "SELECT, DELETE", TABLE).await
}
