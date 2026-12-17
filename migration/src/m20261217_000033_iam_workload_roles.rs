use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        use super::helpers::{created_at, uuid_col, uuid_pk};
        manager
            .create_table(
                Table::create()
                    .table(Alias::new("iam_workload_roles"))
                    .col(uuid_pk(manager))
                    .col(uuid_col(manager, Alias::new("tenant_id")).not_null())
                    .col(ColumnDef::new(Alias::new("issuer")).text().not_null())
                    .col(ColumnDef::new(Alias::new("audience")).text().not_null())
                    .col(ColumnDef::new(Alias::new("subject")).text().not_null())
                    .col(
                        ColumnDef::new(Alias::new("public_key_pem"))
                            .text()
                            .not_null(),
                    )
                    .col(ColumnDef::new(Alias::new("policy")).text().not_null())
                    .col(created_at(manager))
                    .foreign_key(
                        ForeignKey::create()
                            .from(Alias::new("iam_workload_roles"), Alias::new("tenant_id"))
                            .to(Alias::new("tenant_tenants"), Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .add_column(uuid_col(manager, Alias::new("workload_role_id")))
                    .to_owned(),
            )
            .await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .col(Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .exec_stmt(
                Query::delete()
                    .from_table(Alias::new("access_keys"))
                    .and_where(Expr::col(Alias::new("workload_role_id")).is_not_null())
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("idx_access_keys_workload_role")
                    .table(Alias::new("access_keys"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("access_keys"))
                    .drop_column(Alias::new("workload_role_id"))
                    .to_owned(),
            )
            .await?;
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("iam_workload_roles"))
                    .to_owned(),
            )
            .await
    }
}
