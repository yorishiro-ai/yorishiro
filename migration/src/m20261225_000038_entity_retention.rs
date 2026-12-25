//! The history of how each record is kept: reviewed, demoted to reference only, folded away or restored.
//!
//! The log is append-only and a record's state is read from it, so no stored state can disagree with its history.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const EVENTS: &str = "entity_retention_events";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let table = Table::create()
            .table(Alias::new(EVENTS))
            .col(helpers::uuid_pk(manager))
            .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
            .col(helpers::uuid_col(manager, Alias::new("entity_id")).not_null())
            // The record's own event number, assigned under its lock: the clock can step back or differ between processes.
            .col(ColumnDef::new(Alias::new("seq")).big_integer().not_null())
            .col(ColumnDef::new(Alias::new("kind")).text().not_null())
            .col(ColumnDef::new(Alias::new("reason")).text().not_null())
            // What would bring a demoted record back, as its demotion stated it.
            .col(ColumnDef::new(Alias::new("revisit_when")).text())
            .col(helpers::uuid_col(manager, Alias::new("actor_id")).not_null())
            .col(helpers::created_at(manager))
            .foreign_key(
                ForeignKey::create()
                    .name("fk_entity_retention_events_workspace_id")
                    .from(Alias::new(EVENTS), Alias::new("workspace_id"))
                    .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .foreign_key(
                ForeignKey::create()
                    .name("fk_entity_retention_events_entity_id")
                    .from(Alias::new(EVENTS), Alias::new("entity_id"))
                    .to(Alias::new("entity_entities"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .to_owned();
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("entity_retention_events_entity")
                    .table(Alias::new(EVENTS))
                    .unique()
                    .col(Alias::new("workspace_id"))
                    .col(Alias::new("entity_id"))
                    .col(Alias::new("seq"))
                    .to_owned(),
            )
            .await?;
        helpers::enable_rls_with_policy(
            manager,
            EVENTS,
            "workspace_isolation",
            "workspace_id",
            "app.current_workspace",
            false,
        )
        .await?;
        helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", EVENTS).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new(EVENTS)).to_owned())
            .await
    }
}
