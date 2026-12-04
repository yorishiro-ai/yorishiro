use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        crate::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Existing reasons are ambiguous, so existing locks remain operator-owned.
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("system_maintenance"))
                    .add_column(
                        ColumnDef::new(Alias::new("guard_owned"))
                            .boolean()
                            .not_null()
                            .default(false),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("queue_job_lifecycles"))
                    .add_column(crate::helpers::ts_tz_col(
                        manager,
                        Alias::new("first_admitted_at"),
                    ))
                    .to_owned(),
            )
            .await?;
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("queue_worker_polls"))
                    .col(ColumnDef::new(Alias::new("tag")).text().primary_key())
                    .col(crate::helpers::ts_tz_col(manager, Alias::new("last_poll_at")).not_null())
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("queue_worker_polls"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("queue_job_lifecycles"))
                    .drop_column(Alias::new("first_admitted_at"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("system_maintenance"))
                    .drop_column(Alias::new("guard_owned"))
                    .to_owned(),
            )
            .await
    }
}
