//! Types and choices tried before the schema adopts them.
//!
//! A trial lives beside the schema, so trying one out creates no schema version and changes no record.
//! Each sighting says in which scene the existing classification did not fit, and why.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const TRIALS: &str = "schema_trials";
const SIGHTINGS: &str = "schema_trial_sightings";

fn workspace_key(table: &str) -> ForeignKeyCreateStatement {
    ForeignKey::create()
        .name(format!("fk_{table}_workspace_id"))
        .from(Alias::new(table), Alias::new("workspace_id"))
        .to(Alias::new("workspace_workspaces"), Alias::new("id"))
        .on_delete(ForeignKeyAction::Cascade)
        .to_owned()
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let [created_at, updated_at] = helpers::timestamps(manager);
        let trials = Table::create()
            .table(Alias::new(TRIALS))
            .col(helpers::uuid_pk(manager))
            .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
            .col(ColumnDef::new(Alias::new("entity_type")).text().not_null())
            // Empty rather than null, so the unique key also covers a trial of a whole type.
            .col(ColumnDef::new(Alias::new("field")).text().not_null())
            .col(ColumnDef::new(Alias::new("choice")).text().not_null())
            .col(ColumnDef::new(Alias::new("description")).text())
            .col(ColumnDef::new(Alias::new("status")).text().not_null())
            .col(ColumnDef::new(Alias::new("decision_reason")).text())
            .col(helpers::ts_tz_col(manager, Alias::new("decided_at")))
            .col(created_at)
            .col(updated_at)
            .index(
                Index::create()
                    .name("schema_trials_key")
                    .unique()
                    .col(Alias::new("workspace_id"))
                    .col(Alias::new("entity_type"))
                    .col(Alias::new("field"))
                    .col(Alias::new("choice")),
            )
            .foreign_key(&mut workspace_key(TRIALS))
            .to_owned();
        manager.create_table(trials).await?;

        let sightings = Table::create()
            .table(Alias::new(SIGHTINGS))
            .col(helpers::uuid_pk(manager))
            .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
            .col(helpers::uuid_col(manager, Alias::new("trial_id")).not_null())
            .col(ColumnDef::new(Alias::new("scene")).text().not_null())
            .col(ColumnDef::new(Alias::new("reason")).text().not_null())
            // Not a foreign key: the history of why a trial was wanted outlives the record that showed it.
            .col(helpers::uuid_col(manager, Alias::new("entity_id")))
            .col(helpers::uuid_col(manager, Alias::new("actor_id")).not_null())
            .col(helpers::created_at(manager))
            .foreign_key(&mut workspace_key(SIGHTINGS))
            .foreign_key(
                ForeignKey::create()
                    .name("fk_schema_trial_sightings_trial_id")
                    .from(Alias::new(SIGHTINGS), Alias::new("trial_id"))
                    .to(Alias::new(TRIALS), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .to_owned();
        manager.create_table(sightings).await?;
        manager
            .create_index(
                Index::create()
                    .name("schema_trial_sightings_trial")
                    .table(Alias::new(SIGHTINGS))
                    .col(Alias::new("trial_id"))
                    .to_owned(),
            )
            .await?;

        for table in [TRIALS, SIGHTINGS] {
            helpers::enable_rls_with_policy(
                manager,
                table,
                "workspace_isolation",
                "workspace_id",
                "app.current_workspace",
                false,
            )
            .await?;
            helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", table).await?;
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for table in [SIGHTINGS, TRIALS] {
            manager
                .drop_table(Table::drop().table(Alias::new(table)).to_owned())
                .await?;
        }
        Ok(())
    }
}
