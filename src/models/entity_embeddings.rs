//! Variable-dimension embedding storage and workspace reindex operations.

mod failure;
mod indexes;
mod lock;
mod persistence;
mod recovery;
pub(crate) mod reindex;
mod resolution;
mod results;
mod stamp;
mod write;

pub use failure::EmbeddingFailure;
pub use indexes::maintain_workspace_indexes;
pub(crate) use lock::with_reindex_lock;
pub use lock::{
    WorkspaceReindexLockGuard, acquire_workspace_reindex_lock, workspace_reindex_lock_key,
};
pub use recovery::{FailedEmbeddingsPage, RetryFailedEmbeddings};
pub(crate) use recovery::{list_failures_for_actor, retry_failures_for_actor};
pub use reindex::{ReindexFailure, ReindexOutcome, reindex_workspace};
pub(crate) use results::{count_failed_embeddings, record_failure};
pub(crate) use write::EmbeddingWriteOutcome;
pub(crate) use write::sync_embedding_for_snapshot;

pub(crate) const TABLE: &str = "entity_embeddings";

/// Largest embedding width the application stores or searches.
pub(crate) const MAX_EMBEDDING_DIMENSIONS: usize = 4096;
/// pgvector's dense HNSW limit for the full-precision `vector` type.
pub(crate) const PGVECTOR_HNSW_VECTOR_MAX_DIMS: usize = 2000;
/// pgvector's dense HNSW limit for the half-precision `halfvec` type.
pub(crate) const PGVECTOR_HNSW_HALFVEC_MAX_DIMS: usize = 4000;

/// Half-precision index width, or `None` when full precision can be indexed.
pub(crate) fn hnsw_halfvec_dimensions(dimensions: usize) -> Option<usize> {
    (dimensions > PGVECTOR_HNSW_VECTOR_MAX_DIMS)
        .then_some(dimensions.min(PGVECTOR_HNSW_HALFVEC_MAX_DIMS))
}

pub use crate::models::_entities::entity_embeddings::{ActiveModel, Entity, Model};

impl sea_orm::ActiveModelBehavior for ActiveModel {}

pub(crate) fn validate_vector(
    vector: &[f32],
    expected_dimensions: usize,
) -> Result<(), crate::YorishiroError> {
    if vector.is_empty()
        || vector.len() > MAX_EMBEDDING_DIMENSIONS
        || vector.len() != expected_dimensions
        || vector.iter().any(|value| !value.is_finite())
    {
        return Err(crate::YorishiroError::ValidationFailed {
            message: format!(
                "embedding vector must contain {expected_dimensions} finite values, got {} values",
                vector.len()
            ),
            details: vec![],
            hint: "configure the provider to return its declared embedding dimensions".into(),
        });
    }
    // Cosine distance to a vector with no direction is undefined, so a search would silently drop every row it touches.
    if vector.iter().all(|value| *value == 0.0) {
        return Err(crate::YorishiroError::ValidationFailed {
            message: "embedding vector must not be all zeros".into(),
            details: vec![],
            hint: "the provider returned an empty embedding; check its model and input".into(),
        });
    }
    Ok(())
}

pub(crate) fn vector_value(
    backend: sea_orm::DatabaseBackend,
    vector: Vec<f32>,
) -> Result<sea_orm::Value, crate::YorishiroError> {
    use sea_orm::{DatabaseBackend, entity::prelude::PgVector};

    match backend {
        DatabaseBackend::Sqlite => Ok(crate::db::sqlite_vec_blob(&vector).into()),
        DatabaseBackend::Postgres => Ok(PgVector::from(vector).into()),
        _ => Err(crate::YorishiroError::BackendUnsupported {
            message: "embedding storage backend is unsupported".into(),
        }),
    }
}

pub(crate) use reindex::reindex_workspace_as;
pub(crate) use stamp::restamp_workspace_embedding;
