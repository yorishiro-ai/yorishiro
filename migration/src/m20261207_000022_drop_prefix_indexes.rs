//! Drops btree indexes that repeat the leading columns of a unique index on the same table.
//! Every insert and delete paid for both, and no query plan used the shorter one.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

/// Index name, the columns it covered, and the unique index that serves the same lookups.
const INDEXES: [(&str, &str, &str); 6] = [
    (
        "entity_embeddings_workspace_idx",
        "entity_embeddings (workspace_id)",
        "the primary key (workspace_id, entity_id)",
    ),
    (
        "schema_schemas_workspace_id_idx",
        "schema_schemas (workspace_id)",
        "(workspace_id, name, version)",
    ),
    (
        "template_templates_tenant_id_idx",
        "template_templates (tenant_id)",
        "(tenant_id, name)",
    ),
    (
        "template_reviews_template_idx",
        "template_reviews (template_id)",
        "(template_id, tenant_id)",
    ),
    (
        "template_versions_template_idx",
        "template_versions (template_id, version DESC)",
        "(template_id, version), scanned backwards",
    ),
    (
        "workspace_schema_forks_workspace_idx",
        "workspace_schema_forks (workspace_id)",
        "(workspace_id, source_workspace_id, source_schema_name)",
    ),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, _, _) in INDEXES {
            manager
                .get_connection()
                .execute_unprepared(&format!("DROP INDEX IF EXISTS {name}"))
                .await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, definition, _) in INDEXES {
            manager
                .get_connection()
                .execute_unprepared(&format!(
                    "CREATE INDEX IF NOT EXISTS {name} ON {definition}"
                ))
                .await?;
        }
        Ok(())
    }
}
