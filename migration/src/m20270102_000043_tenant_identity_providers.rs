//! The one OIDC identity provider a tenant's IAM users may sign in through.

use sea_orm_migration::prelude::*;

use super::helpers::{enable_rls_with_policy, grant, timestamps, use_transaction, uuid_col};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const TABLE: &str = "tenant_identity_providers";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let [created_at, updated_at] = timestamps(manager);
        manager
            .create_table(
                Table::create()
                    .table(Alias::new(TABLE))
                    .col(
                        uuid_col(manager, Alias::new("tenant_id"))
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(Alias::new("issuer_url")).text().not_null())
                    .col(ColumnDef::new(Alias::new("client_id")).text().not_null())
                    .col(
                        ColumnDef::new(Alias::new("client_secret"))
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(Alias::new("username_claim"))
                            .text()
                            .not_null(),
                    )
                    .col(created_at)
                    .col(updated_at)
                    .foreign_key(
                        ForeignKey::create()
                            .name("fk_tenant_identity_providers_tenant_id")
                            .from(Alias::new(TABLE), Alias::new("tenant_id"))
                            .to(Alias::new("tenant_tenants"), Alias::new("id"))
                            .on_delete(ForeignKeyAction::Cascade),
                    )
                    .to_owned(),
            )
            .await?;
        enable_rls_with_policy(
            manager,
            TABLE,
            "tenant_isolation",
            "tenant_id",
            "app.current_tenant",
            false,
        )
        .await?;
        grant(manager, "SELECT, INSERT, UPDATE, DELETE", TABLE).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new(TABLE)).to_owned())
            .await
    }
}
