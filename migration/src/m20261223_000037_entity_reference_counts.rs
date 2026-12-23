//! Per-record reference evidence: how often a record was returned, opened, used, changed a decision or ignored, per scene and actor.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let [created_at, updated_at] = helpers::timestamps(manager);

        let table = Table::create()
            .table(Alias::new("entity_reference_counts"))
            .col(helpers::uuid_pk(manager))
            .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
            .col(helpers::uuid_col(manager, Alias::new("entity_id")).not_null())
            .col(ColumnDef::new(Alias::new("scene")).text().not_null())
            .col(ColumnDef::new(Alias::new("outcome")).text().not_null())
            .col(helpers::uuid_col(manager, Alias::new("actor_id")).not_null())
            .col(
                ColumnDef::new(Alias::new("count"))
                    .big_integer()
                    .not_null()
                    .default(0),
            )
            .col(ColumnDef::new(Alias::new("last_version")).integer())
            .col(helpers::ts_tz_col(manager, Alias::new("last_at")).not_null())
            .col(created_at)
            .col(updated_at)
            .index(
                Index::create()
                    .name("entity_reference_counts_key")
                    .unique()
                    .col(Alias::new("entity_id"))
                    .col(Alias::new("scene"))
                    .col(Alias::new("outcome"))
                    .col(Alias::new("actor_id")),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_entity_reference_counts_workspace_id")
                    .from(
                        Alias::new("entity_reference_counts"),
                        Alias::new("workspace_id"),
                    )
                    .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_entity_reference_counts_entity_id")
                    .from(
                        Alias::new("entity_reference_counts"),
                        Alias::new("entity_id"),
                    )
                    .to(Alias::new("entity_entities"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .to_owned();

        manager.create_table(table).await?;

        helpers::enable_rls_with_policy(
            manager,
            "entity_reference_counts",
            "workspace_isolation",
            "workspace_id",
            "app.current_workspace",
            false,
        )
        .await?;

        helpers::grant(
            manager,
            "SELECT, INSERT, UPDATE, DELETE",
            "entity_reference_counts",
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("entity_reference_counts"))
                    .to_owned(),
            )
            .await
    }
}
