//! Scene arrivals: the denominator of reference evidence, counted when a scene is reached rather than derived from its outcomes.

use sea_orm_migration::prelude::*;

use super::helpers::{self, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

const TABLE: &str = "scene_arrivals";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let table = Table::create()
            .table(Alias::new(TABLE))
            .col(helpers::uuid_pk(manager))
            .col(helpers::uuid_col(manager, Alias::new("workspace_id")).not_null())
            .col(ColumnDef::new(Alias::new("scene")).text().not_null())
            .col(helpers::uuid_col(manager, Alias::new("actor_id")).not_null())
            .col(helpers::json_col(manager, Alias::new("materials")).not_null())
            .col(
                ColumnDef::new(Alias::new("has_material"))
                    .boolean()
                    .not_null(),
            )
            .col(ColumnDef::new(Alias::new("shadow")).boolean().not_null())
            .col(helpers::json_col(manager, Alias::new("outcomes")))
            .col(helpers::ts_tz_col(manager, Alias::new("declared_at")))
            .col(helpers::created_at(manager))
            .foreign_key(
                ForeignKey::create()
                    .name("fk_scene_arrivals_workspace_id")
                    .from(Alias::new(TABLE), Alias::new("workspace_id"))
                    .to(Alias::new("workspace_workspaces"), Alias::new("id"))
                    .on_delete(ForeignKeyAction::Cascade),
            )
            .to_owned();
        manager.create_table(table).await?;
        manager
            .create_index(
                Index::create()
                    .name("idx_scene_arrivals_workspace_scene")
                    .table(Alias::new(TABLE))
                    .col(Alias::new("workspace_id"))
                    .col(Alias::new("scene"))
                    .col(Alias::new("id"))
                    .to_owned(),
            )
            .await?;
        helpers::enable_rls_with_policy(
            manager,
            TABLE,
            "workspace_isolation",
            "workspace_id",
            "app.current_workspace",
            false,
        )
        .await?;
        helpers::grant(manager, "SELECT, INSERT, UPDATE, DELETE", TABLE).await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(Alias::new(TABLE)).to_owned())
            .await
    }
}
