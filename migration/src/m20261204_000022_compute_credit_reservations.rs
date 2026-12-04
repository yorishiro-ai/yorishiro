use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("compute_credit_ledger"))
                    .add_column(crate::helpers::uuid_col(
                        manager,
                        Alias::new("reservation_id"),
                    ))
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

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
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
}
