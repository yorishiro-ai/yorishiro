//! Makes policy names unique ignoring case, as AWS does, with the lowercase key groups already use.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        super::helpers::use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let table = Alias::new("iam_policies");
        // SQLite cannot add a NOT NULL column without a default; the application always writes the key.
        manager
            .alter_table(
                Table::alter()
                    .table(table.clone())
                    .add_column(
                        ColumnDef::new(Alias::new("name_key"))
                            .text()
                            .not_null()
                            .default(""),
                    )
                    .to_owned(),
            )
            .await?;
        manager
            .exec_stmt(
                Query::update()
                    .table(table.clone())
                    .value(Alias::new("name_key"), Expr::cust("lower(name)"))
                    .to_owned(),
            )
            .await?;
        super::helpers::pg_only(
            manager,
            "ALTER TABLE iam_policies ALTER COLUMN name_key DROP DEFAULT",
        )
        .await?;
        manager
            .create_index(
                Index::create()
                    .name("uq_iam_policies_tenant_id_name_key")
                    .table(table.clone())
                    .col(Alias::new("tenant_id"))
                    .col(Alias::new("name_key"))
                    .unique()
                    .to_owned(),
            )
            .await?;
        manager
            .drop_index(
                Index::drop()
                    .name("uq_iam_policies_tenant_id_name")
                    .table(table)
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "policy names that differ only in case could not be restored to a case-sensitive index"
                .into(),
        ))
    }
}
