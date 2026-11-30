use super::helpers;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(up_billing(manager)).await?;
        Box::pin(up_compute_credit_ledger(manager)).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        Box::pin(down_compute_credit_ledger(manager)).await?;
        Box::pin(down_billing(manager)).await?;
        Ok(())
    }
}

async fn up_billing(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);
    manager
        .create_table(
            Table::create()
                .table(Alias::new("tenant_billing"))
                .col(
                    helpers::uuid_col(manager, Alias::new("tenant_id"))
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("plan")).text())
                .col(
                    ColumnDef::new(Alias::new("stripe_customer_id"))
                        .text()
                        .unique_key(),
                )
                .col(created_at)
                .col(updated_at)
                .foreign_key(
                    ForeignKey::create()
                        .name("fk_tenant_billing_tenant_id")
                        .from(Alias::new("tenant_billing"), Alias::new("tenant_id"))
                        .to(Alias::new("tenant_tenants"), Alias::new("id"))
                        .on_delete(ForeignKeyAction::Cascade),
                )
                .to_owned(),
        )
        .await?;

    helpers::enable_rls_with_policy(
        manager,
        "tenant_billing",
        "tenant_billing_isolation",
        "tenant_id",
        "app.current_tenant",
        false,
    )
    .await?;

    manager
        .create_table(
            Table::create()
                .table(Alias::new("stripe_events"))
                .col(
                    ColumnDef::new(Alias::new("event_id"))
                        .text()
                        .not_null()
                        .primary_key(),
                )
                .col(ColumnDef::new(Alias::new("event_type")).text().not_null())
                .col(ColumnDef::new(Alias::new("customer_id")).text())
                .col(helpers::ts_tz_col(manager, Alias::new("stripe_created")).not_null())
                .col(helpers::created_at(manager))
                .col(ColumnDef::new(Alias::new("subscription_id")).text())
                .col(ColumnDef::new(Alias::new("subscription_plan")).text())
                .to_owned(),
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .name("stripe_events_customer_id_idx")
                .table(Alias::new("stripe_events"))
                .col(Alias::new("customer_id"))
                .col(Alias::new("stripe_created"))
                .and_where(Expr::col(Alias::new("customer_id")).is_not_null())
                .to_owned(),
        )
        .await?;

    Ok(())
}

async fn down_billing(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(Table::drop().table(Alias::new("stripe_events")).to_owned())
        .await?;

    manager
        .drop_table(Table::drop().table(Alias::new("tenant_billing")).to_owned())
        .await?;

    Ok(())
}

async fn up_compute_credit_ledger(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let [created_at, updated_at] = helpers::timestamps(manager);

    let mut table = Table::create()
        .table(Alias::new("compute_credit_ledger"))
        .col(helpers::uuidv7_pk(manager))
        .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
        .col(
            ColumnDef::new(Alias::new("amount"))
                .big_integer()
                .not_null(),
        )
        .col(
            ColumnDef::new(Alias::new("transaction_type"))
                .text()
                .not_null(),
        )
        .col(created_at)
        .col(updated_at)
        .foreign_key(
            ForeignKey::create()
                .name("fk_compute_credit_ledger_workspace_id")
                .from(
                    Alias::new("compute_credit_ledger"),
                    Alias::new("workspace_id"),
                )
                .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                .on_delete(ForeignKeyAction::Cascade),
        )
        .to_owned();

    manager
        .create_table(
            table
                .check((
                    Alias::new("compute_credit_ledger_transaction_type_check"),
                    Expr::cust("transaction_type IN ('earn', 'spend')"),
                ))
                .to_owned(),
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .name("compute_credit_ledger_workspace_id_created_at_idx")
                .table(Alias::new("compute_credit_ledger"))
                .col(Alias::new("workspace_id"))
                .col((Alias::new("created_at"), IndexOrder::Desc))
                .to_owned(),
        )
        .await?;

    helpers::grant(manager, "SELECT, INSERT", "compute_credit_ledger").await?;

    Ok(())
}

async fn down_compute_credit_ledger(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .drop_table(
            Table::drop()
                .table(Alias::new("compute_credit_ledger"))
                .to_owned(),
        )
        .await?;

    Ok(())
}
