//! Indexes for queries that scanned a whole table, and the removal of a grant nothing uses.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const INDEXES: [(&str, &str); 5] = [
    // The cascade from `entity_entities` deletes by `entity_id` alone, which the `(workspace_id, entity_id)` key cannot serve.
    (
        "entity_embeddings_entity_idx",
        "entity_embeddings (entity_id)",
    ),
    // The retention purge deletes by age across tenants.
    ("api_events_created_at_idx", "api_events (created_at)"),
    // The REST list orders by newest first within a workspace, whatever the entity type.
    (
        "entity_entities_workspace_created_idx",
        "entity_entities (workspace_id, created_at DESC, id DESC)",
    ),
    (
        "queue_job_lifecycles_running_concurrency_idx",
        "queue_job_lifecycles (concurrency_key) WHERE status = 'running'",
    ),
    (
        "queue_job_lifecycles_workspace_job_idx",
        "queue_job_lifecycles (workspace_id, job_name, status)",
    ),
];

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let connection = manager.get_connection();
        for (name, definition) in INDEXES {
            connection
                .execute_unprepared(&format!(
                    "CREATE INDEX IF NOT EXISTS {name} ON {definition}"
                ))
                .await?;
        }
        // The credit ledger has no tenant column to carry a row-level policy, and only identity-pool code reaches it.
        crate::helpers::pg_only(
            manager,
            "REVOKE SELECT, INSERT ON compute_credit_ledger FROM yorishiro_app",
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        crate::helpers::grant(manager, "SELECT, INSERT", "compute_credit_ledger").await?;
        let connection = manager.get_connection();
        for (name, _) in INDEXES {
            connection
                .execute_unprepared(&format!("DROP INDEX IF EXISTS {name}"))
                .await?;
        }
        Ok(())
    }
}
