use super::helpers;
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_query::ExprTrait;

const MUTABLE: &str = "SELECT, INSERT, UPDATE, DELETE";

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(up_credit_reservations(manager)).await?;
        Box::pin(up_compute_nodes(manager)).await?;
        Box::pin(up_compute_chunks(manager)).await?;
        Box::pin(up_chunk_results(manager)).await?;
        Box::pin(up_daily_token_usage(manager)).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("compute_daily_token_usage"))
                    .to_owned(),
            )
            .await?;
        drop_chunk_results(manager).await?;
        Box::pin(down_compute_chunks(manager)).await?;
        Box::pin(down_compute_nodes(manager)).await?;
        Box::pin(down_credit_reservations(manager)).await
    }
}

async fn up_daily_token_usage(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let table = Alias::new("compute_daily_token_usage");
    let tenant = Alias::new("tenant_id");
    let day = Alias::new("usage_day");
    let reserved = Alias::new("reserved_tokens");
    let actual = Alias::new("actual_tokens");
    let mut chunk = helpers::uuid_col(manager, Alias::new("chunk_id"));
    // Charges outlive chunk cleanup, so the logical chunk ID has no foreign key.
    manager
        .create_table(
            Table::create()
                .table(table.clone())
                .col(chunk.not_null().primary_key())
                .col(helpers::uuid_col(manager, tenant.clone()).not_null())
                .col(ColumnDef::new(day.clone()).date().not_null())
                .col(ColumnDef::new(reserved.clone()).big_integer().not_null())
                .col(ColumnDef::new(actual.clone()).big_integer())
                .foreign_key(
                    ForeignKey::create()
                        .from(table.clone(), tenant.clone())
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .check((
                    Alias::new("compute_daily_reserved_nonnegative"),
                    Expr::col(reserved.clone()).gte(0),
                ))
                .check((
                    Alias::new("compute_daily_actual_within_reservation"),
                    Expr::col(actual.clone())
                        .gte(0)
                        .and(Expr::col(actual).lte(Expr::col(reserved))),
                ))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("compute_daily_token_usage_tenant_day_idx")
                .table(table)
                .col(tenant)
                .col(day)
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "compute_daily_token_usage",
        "tenant_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;
    helpers::grant(manager, MUTABLE, "compute_daily_token_usage").await
}

async fn up_credit_reservations(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new("compute_credit_ledger"))
                .add_column(helpers::uuid_col(manager, Alias::new("reservation_id")))
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("compute_credit_ledger_reservation_event_idx")
                .table(Alias::new("compute_credit_ledger"))
                .col(Alias::new("workspace_id"))
                .col(Alias::new("reservation_id"))
                .col(Alias::new("transaction_type"))
                .unique()
                .to_owned(),
        )
        .await
}

async fn down_credit_reservations(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_index(
            Index::drop()
                .name("compute_credit_ledger_reservation_event_idx")
                .table(Alias::new("compute_credit_ledger"))
                .to_owned(),
        )
        .await?;
    manager
        .alter_table(
            Table::alter()
                .table(Alias::new("compute_credit_ledger"))
                .drop_column(Alias::new("reservation_id"))
                .to_owned(),
        )
        .await
}

async fn up_compute_nodes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(Alias::new("compute_nodes"))
                .col(helpers::uuidv7_pk(manager))
                .col(helpers::uuid_col(manager, Alias::new("tenant_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("owner_user_id")))
                .col(
                    ColumnDef::new(Alias::new("model_version"))
                        .text()
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("capacity")).integer().not_null())
                .col(ColumnDef::new(Alias::new("status")).text().not_null())
                .col(
                    ColumnDef::new(Alias::new("generation"))
                        .integer()
                        .not_null()
                        .default(1),
                )
                .col(helpers::ts_tz_col(manager, Alias::new("lease_until")))
                .col(created_at)
                .col(updated_at)
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_nodes_tenant_id")
                        .from(Alias::new("compute_nodes"), Alias::new("tenant_id"))
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_nodes_owner_user_id")
                        .from(Alias::new("compute_nodes"), Alias::new("owner_user_id"))
                        .to(Alias::new("user_users"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::SetNull),
                )
                .check((
                    Alias::new("compute_nodes_status_check"),
                    Expr::col(Alias::new("status")).is_in(["active", "stopped", "removed"]),
                ))
                .check((
                    Alias::new("compute_nodes_capacity_check"),
                    Expr::col(Alias::new("capacity")).gt(0),
                ))
                .check((
                    Alias::new("compute_nodes_generation_check"),
                    Expr::col(Alias::new("generation")).gte(1),
                ))
                .to_owned(),
        )
        .await?;
    // Claims reference a node by (id, tenant_id), so a cross-tenant claim cannot
    // resolve the foreign key at all.
    manager
        .create_index(
            Index::create()
                .name("uq_compute_nodes_tenant_id_id")
                .table(Alias::new("compute_nodes"))
                .col(Alias::new("id"))
                .col(Alias::new("tenant_id"))
                .unique()
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("compute_nodes_tenant_id_status_idx")
                .table(Alias::new("compute_nodes"))
                .col(Alias::new("tenant_id"))
                .col(Alias::new("status"))
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "compute_nodes",
        "tenant_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;
    helpers::grant(manager, MUTABLE, "compute_nodes").await?;
    Ok(())
}

async fn up_compute_chunks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(Alias::new("compute_chunks"))
                .col(helpers::uuidv7_pk(manager))
                .col(helpers::uuid_col(manager, Alias::new("tenant_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
                // The parent job ledger row stays evidence after the lifecycle is
                // cancelled or deleted, so there is deliberately no foreign key
                // (the same shape as `import_staging.lifecycle_id`).
                .col(helpers::uuid_col(manager, Alias::new("parent_job_id")).not_null())
                .col(
                    ColumnDef::new(Alias::new("split_order"))
                        .integer()
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Alias::new("split_count"))
                        .integer()
                        .not_null(),
                )
                .col(ColumnDef::new(Alias::new("model_version")).text().not_null())
                .col(helpers::json_col(manager, Alias::new("split")).not_null())
                .col(ColumnDef::new(Alias::new("status")).text().not_null())
                .col(helpers::uuid_col(manager, Alias::new("claimed_node_id")))
                .col(
                    ColumnDef::new(Alias::new("claim_generation"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .col(
                    ColumnDef::new(Alias::new("claim_attempt"))
                        .integer()
                        .not_null()
                        .default(0),
                )
                .col(created_at)
                .col(updated_at)
                .col(helpers::ts_tz_col(manager, Alias::new("completed_at")))
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunks_tenant_id")
                        .from(Alias::new("compute_chunks"), Alias::new("tenant_id"))
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunks_workspace_id")
                        .from(Alias::new("compute_chunks"), Alias::new("workspace_id"))
                        .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunks_claimed_node")
                        .from_tbl(Alias::new("compute_chunks"))
                        .from_col(Alias::new("claimed_node_id"))
                        .from_col(Alias::new("tenant_id"))
                        .to_tbl(Alias::new("compute_nodes"))
                        .to_col(Alias::new("id"))
                        .to_col(Alias::new("tenant_id"))
                        .on_delete(ForeignKeyAction::Restrict),
                )
                .check((
                    Alias::new("compute_chunks_status_check"),
                    Expr::col(Alias::new("status")).is_in(["pending", "claimed", "failed"]),
                ))
                .check((
                    Alias::new("compute_chunks_split_order_check"),
                    Expr::col(Alias::new("split_order")).gte(0).and(
                        Expr::col(Alias::new("split_order"))
                            .lt(Expr::col(Alias::new("split_count"))),
                    ),
                ))
                .check((
                    Alias::new("compute_chunks_split_count_check"),
                    Expr::col(Alias::new("split_count")).gt(0),
                ))
                .check((
                    Alias::new("compute_chunks_claim_state_check"),
                    valid_claim_state(),
                ))
                .to_owned(),
        )
        .await?;
    index_compute_chunks(manager).await?;
    helpers::enable_rls_with_policy(
        manager,
        "compute_chunks",
        "tenant_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;
    helpers::grant(manager, MUTABLE, "compute_chunks").await
}

fn valid_claim_state() -> Expr {
    let status = Expr::col(Alias::new("status"));
    let node_id = Expr::col(Alias::new("claimed_node_id"));
    let generation = Expr::col(Alias::new("claim_generation"));
    let pending = status
        .clone()
        .eq("pending")
        .and(node_id.clone().is_null())
        .and(generation.clone().eq(0));
    let claimed = status
        .is_in(["claimed", "failed"])
        .and(node_id.is_not_null())
        .and(generation.gt(0))
        .and(Expr::col(Alias::new("claim_attempt")).gt(0));
    pending.or(claimed)
}

async fn index_compute_chunks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_index(
            Index::create()
                .name("uq_compute_chunks_parent_job_id_split_order")
                .table(Alias::new("compute_chunks"))
                .col(Alias::new("parent_job_id"))
                .col(Alias::new("split_order"))
                .unique()
                .to_owned(),
        )
        .await?;
    manager
        .create_index(
            Index::create()
                .name("compute_chunks_claimed_node_id_status_idx")
                .table(Alias::new("compute_chunks"))
                .col(Alias::new("claimed_node_id"))
                .col(Alias::new("status"))
                .to_owned(),
        )
        .await
}

async fn down_compute_nodes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(Table::drop().table(Alias::new("compute_nodes")).to_owned())
        .await?;
    Ok(())
}

async fn down_compute_chunks(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(Table::drop().table(Alias::new("compute_chunks")).to_owned())
        .await?;
    Ok(())
}

/// Vectors a chunk computed stay here until the whole reindex publishes them.
/// The column follows `entity_embeddings`: pgvector on PostgreSQL, a blob on SQLite.
async fn up_chunk_results(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let embedding = helpers::by_backend(
        manager,
        ColumnDef::new(Alias::new("embedding"))
            .vector(None)
            .not_null()
            .to_owned(),
        ColumnDef::new(Alias::new("embedding"))
            .blob()
            .not_null()
            .to_owned(),
    );
    let table = Alias::new("compute_chunk_results");
    manager
        .create_table(
            Table::create()
                .table(table.clone())
                .col(helpers::uuid_col(manager, Alias::new("chunk_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("entity_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("tenant_id")).not_null())
                .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
                .col(
                    ColumnDef::new(Alias::new("embedding_sync_token"))
                        .text()
                        .not_null(),
                )
                .col(embedding)
                .primary_key(
                    Index::create()
                        .col(Alias::new("chunk_id"))
                        .col(Alias::new("entity_id")),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunk_results_chunk_id")
                        .from(table.clone(), Alias::new("chunk_id"))
                        .to(Alias::new("compute_chunks"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunk_results_entity_id")
                        .from(table.clone(), Alias::new("entity_id"))
                        .to(Alias::new("entity_entities"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_compute_chunk_results_tenant_id")
                        .from(table.clone(), Alias::new("tenant_id"))
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;
    helpers::enable_rls_with_policy(
        manager,
        "compute_chunk_results",
        "tenant_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;
    helpers::grant(manager, MUTABLE, "compute_chunk_results").await
}

async fn drop_chunk_results(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("compute_chunk_results"))
                .to_owned(),
        )
        .await
}
