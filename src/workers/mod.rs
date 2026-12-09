//! Background work: the jobs themselves, and the machinery that routes, runs and recovers them.
//!
//! No worker sets Loco's `max_retries`: a failed job stays `failed` on its lifecycle row and is re-run explicitly, for example by `resync_embeddings`.

pub mod embedding_sync;
pub mod fill_defaults;
pub(crate) mod import;
pub(crate) mod job_name;
pub mod query_embedding;
pub mod reindex;
pub mod startup_reindex;
pub(crate) mod undo;

pub mod dispatch;
pub mod lifecycle;
pub mod queue;
pub mod registry;
pub mod start;
pub mod target;

/// Bounds the embedding work one process runs at once; every worker that embeds takes a permit first.
pub(crate) async fn embedding_permit(
    ctx: &loco_rs::app::AppContext,
) -> Result<tokio::sync::OwnedSemaphorePermit, crate::YorishiroError> {
    use crate::error::{OptionExt, ResultExt};

    ctx.shared_store
        .get::<std::sync::Arc<tokio::sync::Semaphore>>()
        .or_internal("embedding concurrency missing")?
        .acquire_owned()
        .await
        .internal()
}
