//! Per-record evidence kept beside the entity.
//!
//! - How often a record was returned, opened, used, changed a decision or ignored, per scene and actor.
//! - Why and when a document embedding failed, so a failure can be found and explained without the server log.
//! - The `updated_at` of an entity's last change that counts for staleness, and the same value on a relation as it was when the reference was recorded, so a relation stays fresh when its target changes only in fields marked `x-stale: false`.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

/// Columns added to existing tables, in the order they are added.
const ADDED_COLUMNS: [(&str, &str); 4] = [
    ("entity_entities", "embedding_result_error"),
    ("entity_entities", "embedding_result_failed_at"),
    ("entity_entities", "stale_basis"),
    ("entity_relations", "reference_basis"),
];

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

        // One column per statement: SQLite cannot add several in one `ALTER TABLE`.
        for (table, column) in ADDED_COLUMNS {
            let definition = if column == "embedding_result_error" {
                ColumnDef::new(Alias::new(column)).text().to_owned()
            } else {
                helpers::ts_tz_col(manager, Alias::new(column))
            };
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(table))
                        .add_column(definition)
                        .to_owned(),
                )
                .await?;
        }

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (table, column) in ADDED_COLUMNS.iter().rev() {
            manager
                .alter_table(
                    Table::alter()
                        .table(Alias::new(*table))
                        .drop_column(Alias::new(*column))
                        .to_owned(),
                )
                .await?;
        }
        manager
            .drop_table(
                Table::drop()
                    .table(Alias::new("entity_reference_counts"))
                    .to_owned(),
            )
            .await
    }
}
