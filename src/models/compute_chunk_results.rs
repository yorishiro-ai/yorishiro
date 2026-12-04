//! The `compute_chunk_results` table: vectors a chunk computed, held until the reindex publishes them.

pub use crate::models::_entities::compute_chunk_results::{ActiveModel, Entity, Model};
use sea_orm::entity::prelude::*;

/// Written by hand because the generated `Model` carries `embedding_sync_token`, which the entity hardening script strips `Debug` from.
/// The token and the vector never belong in a log line, so only the identifiers are shown.
impl std::fmt::Debug for Model {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ComputeChunkResult")
            .field("chunk_id", &self.chunk_id)
            .field("entity_id", &self.entity_id)
            .field("workspace_id", &self.workspace_id)
            .finish_non_exhaustive()
    }
}

impl ActiveModelBehavior for ActiveModel {}
