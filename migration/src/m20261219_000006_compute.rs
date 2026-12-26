//! Baseline: the compute nodes, the chunks they claim, their results, and the credit and token accounting.

use sea_orm_migration::prelude::*;
use sea_orm_migration::schema::{big_integer, big_integer_null, integer, text};

use super::helpers::{
    self, CRUD, by_backend, grant, json_col, references, tenant_rls, timestamps, ts_tz_col,
    uuid_col, uuid_pk,
};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(credit_ledger(manager)).await?;
        Box::pin(nodes(manager)).await?;
        Box::pin(chunks(manager)).await?;
        Box::pin(chunk_results(manager)).await?;
        Box::pin(daily_token_usage(manager)).await
    }
}

async fn isolate(manager: &SchemaManager<'_>, table: &str) -> Result<(), DbErr> {
    tenant_rls(manager, table, false).await?;
    grant(manager, CRUD, table).await
}

fn tenant_key(table: &'static str) -> ForeignKeyCreateStatement {
    references(
        table,
        "tenant_id",
        "tenant_tenants",
        ForeignKeyAction::Cascade,
    )
}

/// The ledger has no tenant column to carry a row-level policy, so only identity-pool code reaches it.
async fn credit_ledger(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "compute_credit_ledger";
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(big_integer("amount"))
                .col(text("transaction_type"))
                .col(created)
                .col(updated)
                .col(uuid_col(manager, "reservation_id"))
                .foreign_key(&mut references(
                    TABLE,
                    "workspace_id",
                    "workspace_workspaces",
                    ForeignKeyAction::Cascade,
                ))
                .check((
                    "compute_credit_ledger_transaction_type_check",
                    Expr::cust("transaction_type IN ('earn', 'spend')"),
                ))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("compute_credit_ledger_workspace_id_created_at_idx")
                .table(TABLE)
                .col("workspace_id")
                .col(("created_at", IndexOrder::Desc))
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "compute_credit_ledger_reservation_event_idx",
        TABLE,
        &["workspace_id", "reservation_id", "transaction_type"],
    )
    .await
}

async fn nodes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "compute_nodes";
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "owner_user_id"))
                .col(text("model_version"))
                .col(integer("capacity"))
                .col(text("status"))
                .col(integer("generation").default(1))
                .col(ts_tz_col(manager, "lease_until"))
                .col(created)
                .col(updated)
                .foreign_key(&mut tenant_key(TABLE))
                .foreign_key(&mut references(
                    TABLE,
                    "owner_user_id",
                    "user_users",
                    ForeignKeyAction::SetNull,
                ))
                .to_owned(),
        )
        .await?;
    // Claims reference a node by (id, tenant_id), so a cross-tenant claim cannot resolve the foreign key at all.
    helpers::unique_index(
        manager,
        "uq_compute_nodes_tenant_id_id",
        TABLE,
        &["id", "tenant_id"],
    )
    .await?;
    helpers::index(
        manager,
        "compute_nodes_tenant_id_status_idx",
        TABLE,
        &["tenant_id", "status"],
    )
    .await?;
    isolate(manager, TABLE).await
}

async fn chunks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "compute_chunks";
    let [created, updated] = timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_pk(manager))
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "workspace_id").not_null())
                // The parent job ledger row stays evidence after the lifecycle is cancelled or deleted, so there is deliberately no foreign key (the same shape as `import_staging.lifecycle_id`).
                .col(uuid_col(manager, "parent_job_id").not_null())
                .col(integer("split_order"))
                .col(integer("split_count"))
                .col(text("model_version"))
                .col(json_col(manager, "split").not_null())
                .col(text("status"))
                .col(uuid_col(manager, "claimed_node_id"))
                .col(integer("claim_generation").default(0))
                .col(integer("claim_attempt").default(0))
                .col(created)
                .col(updated)
                .col(ts_tz_col(manager, "completed_at"))
                .foreign_key(&mut tenant_key(TABLE))
                .foreign_key(&mut references(
                    TABLE,
                    "workspace_id",
                    "workspace_workspaces",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunks_claimed_node")
                        .from_tbl(TABLE)
                        .from_col("claimed_node_id")
                        .from_col("tenant_id")
                        .to_tbl("compute_nodes")
                        .to_col("id")
                        .to_col("tenant_id")
                        .on_delete(ForeignKeyAction::Restrict),
                )
                .check((
                    "compute_chunks_claim_state_check",
                    Expr::cust(
                        "(status = 'pending' AND claimed_node_id IS NULL AND claim_generation = 0) \
                         OR (status IN ('claimed', 'failed') AND claimed_node_id IS NOT NULL \
                             AND claim_generation > 0 AND claim_attempt > 0)",
                    ),
                ))
                .to_owned(),
        )
        .await?;
    helpers::unique_index(
        manager,
        "uq_compute_chunks_parent_job_id_split_order",
        TABLE,
        &["parent_job_id", "split_order"],
    )
    .await?;
    helpers::index(
        manager,
        "compute_chunks_claimed_node_id_status_idx",
        TABLE,
        &["claimed_node_id", "status"],
    )
    .await?;
    isolate(manager, TABLE).await
}

/// Vectors a chunk computed stay here until the whole reindex publishes them.
/// The column follows `entity_embeddings`: pgvector on PostgreSQL, a blob on SQLite.
async fn chunk_results(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "compute_chunk_results";
    let embedding = by_backend(
        manager,
        ColumnDef::new("embedding")
            .vector(None)
            .not_null()
            .to_owned(),
        ColumnDef::new("embedding").blob().not_null().to_owned(),
    );
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_col(manager, "chunk_id").not_null())
                .col(uuid_col(manager, "entity_id").not_null())
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(uuid_col(manager, "workspace_id").not_null())
                .col(text("embedding_sync_token"))
                .col(embedding)
                .primary_key(Index::create().col("chunk_id").col("entity_id"))
                .foreign_key(&mut references(
                    TABLE,
                    "chunk_id",
                    "compute_chunks",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut references(
                    TABLE,
                    "entity_id",
                    "entity_entities",
                    ForeignKeyAction::Cascade,
                ))
                .foreign_key(&mut tenant_key(TABLE))
                .to_owned(),
        )
        .await?;
    isolate(manager, TABLE).await
}

async fn daily_token_usage(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    const TABLE: &str = "compute_daily_token_usage";
    // Charges outlive chunk cleanup, so the logical chunk ID has no foreign key.
    manager
        .create_table(
            Table::create()
                .table(TABLE)
                .col(uuid_col(manager, "chunk_id").not_null().primary_key())
                .col(uuid_col(manager, "tenant_id").not_null())
                .col(ColumnDef::new("usage_day").date().not_null())
                .col(big_integer("reserved_tokens"))
                .col(big_integer_null("actual_tokens"))
                .foreign_key(
                    ForeignKey::create()
                        .from(TABLE, "tenant_id")
                        .to("tenant_tenants", "id")
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    helpers::index(
        manager,
        "compute_daily_token_usage_tenant_day_idx",
        TABLE,
        &["tenant_id", "usage_day"],
    )
    .await?;
    isolate(manager, TABLE).await
}
