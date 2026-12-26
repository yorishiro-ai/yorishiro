//! Records which endpoint produced a workspace's vectors, so vectors from two endpoints are never searched together.
//! `NULL` means the deployment's own endpoint.
//! A query embedding request carries the source of the provider that answered it, so the search compares that and not a later one.

use sea_orm_migration::prelude::*;

use super::helpers::{json_col, use_transaction};

#[derive(DeriveMigrationName)]
pub(crate) struct Migration;

/// A workspace with its own endpoint, stamped with that endpoint's model, width and prefix, takes its vectors from it.
/// A migration cannot know whether the assignment is in effect, so the running application compares the recorded endpoint with the one it uses and reindexes only on a difference.
const BACKFILL: &str = "
UPDATE workspace_workspaces SET embedding_source = (
  SELECT k.base_url FROM workspace_embedding_keys k
   WHERE k.workspace_id = workspace_workspaces.id
     AND k.model = workspace_workspaces.embedding_model
     AND k.dimensions = workspace_workspaces.embedding_dimensions
     AND k.document_prefix = workspace_workspaces.embedding_document_prefix
)";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        use_transaction()
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("workspace_workspaces"))
                    .add_column(ColumnDef::new(Alias::new("embedding_source")).text())
                    .to_owned(),
            )
            .await?;
        manager
            .get_connection()
            .execute_unprepared(BACKFILL)
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("query_embedding_requests"))
                    .add_column(json_col(manager, Alias::new("vector_source")))
                    .to_owned(),
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("query_embedding_requests"))
                    .drop_column(Alias::new("vector_source"))
                    .to_owned(),
            )
            .await?;
        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new("workspace_workspaces"))
                    .drop_column(Alias::new("embedding_source"))
                    .to_owned(),
            )
            .await
    }
}
