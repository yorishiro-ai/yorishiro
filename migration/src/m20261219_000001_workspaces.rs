//! Baseline: workspaces and their per-workspace credentials and worker class.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, boolean, integer, integer_null, text, text_null};
use sea_orm_migration::sea_orm::DbBackend;

use super::helpers::{
    self, created_at, grant, json_col, references, tenant_rls, timestamps, uuid_col, uuid_pk,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(workspaces(manager)).await?;
        Box::pin(credentials(manager)).await
    }
}

async fn workspaces(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let mut name = text("name");
    let mut name_key = text("name_key");
    // Only SQLite declares an empty default; the application always writes both.
    if manager.get_database_backend() == DbBackend::Sqlite {
        name.default("");
        name_key.default("");
    }
    manager
        .create_table(
            Table::create()
                .table("workspace_workspaces")
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(integer_null("max_entities"))
                .col(text("status").default("schema_pending"))
                .col(text_null("embedding_model"))
                .col(integer_null("embedding_dimensions"))
                .col(text("embedding_document_prefix").default(""))
                .col(big_integer("embedding_content_revision").default(0))
                .col(big_integer("embedding_revision").default(0))
                .col(created_at(manager))
                .col(boolean("embedding_reindexing").default(false))
                .col(json_col(manager, "resource_tags").not_null().default("{}"))
                .col(name)
                .col(name_key)
                .col(text("versioning").default("disabled"))
                .foreign_key(&mut references(
                    "workspace_workspaces",
                    "tenant_id",
                    "tenant_tenants",
                    ForeignKeyAction::Cascade,
                ))
                .check((
                    "workspace_workspaces_status_check",
                    Expr::cust("status IN ('schema_pending', 'active')"),
                ))
                .check((
                    "workspace_workspaces_embedding_dimensions_check",
                    Expr::cust("embedding_dimensions IS NULL OR embedding_dimensions > 0"),
                ))
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "uq_workspace_workspaces_tenant_id_name_key",
        "workspace_workspaces",
        &["tenant_id", "name_key"],
    )
    .await?;
    // Schema forks reference a workspace together with its tenant.
    helpers::unique_key(
        manager,
        "workspace_workspaces",
        "workspace_workspaces_id_tenant_id_key",
        "workspace_workspaces_id_tenant_key",
        "id, tenant_id",
    )
    .await?;
    tenant_rls(manager, "workspace_workspaces", false).await?;
    grant(manager, "SELECT", "workspace_workspaces").await?;
    helpers::pg_only(
        manager,
        "GRANT UPDATE (status, embedding_content_revision, embedding_revision, embedding_reindexing) ON workspace_workspaces TO yorishiro_app;",
    )
    .await
}

/// Each table holds at most one row per workspace.
fn per_workspace(table: &'static str) -> TableCreateStatement {
    Table::create()
        .table(table)
        .foreign_key(&mut references(
            table,
            "workspace_id",
            "workspace_workspaces",
            ForeignKeyAction::Cascade,
        ))
        .to_owned()
}

async fn credentials(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let workspace_id = || {
        uuid_col(manager, "workspace_id")
            .not_null()
            .primary_key()
            .to_owned()
    };
    let [key_created, key_updated] = timestamps(manager);
    manager
        .create_table(
            per_workspace("workspace_embedding_keys")
                .col(text("query_instruction").default(""))
                .col(text("document_prefix").default(""))
                .col(workspace_id())
                .col(text("base_url"))
                .col(text("model"))
                .col(text("api_key"))
                .col(integer("dimensions"))
                .col(boolean("send_dimensions_param").default(false))
                .col(key_created)
                .col(key_updated)
                .to_owned(),
        )
        .await?;

    let [class_created, class_updated] = timestamps(manager);
    manager
        .create_table(
            per_workspace("workspace_worker_classes")
                .col(workspace_id())
                .col(text("worker_class"))
                .col(class_created)
                .col(class_updated)
                .check(Expr::cust(
                    "worker_class IN ('tenant_private', 'official', 'shared')",
                ))
                .to_owned(),
        )
        .await
}
