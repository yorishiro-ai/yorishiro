//! Serializes reindexes of one workspace across processes and runs one under that lock.
//!
//! PostgreSQL takes a session-scoped advisory lock on a detached connection; SQLite relies on the model's transactional writes.

use sea_orm::sqlx::Connection;
use uuid::Uuid;

/// Runs `work` while holding the workspace's reindex lock.
///
/// The lock namespace is separate from entity quota locks, which are not held during provider calls.
/// It does not time out, because a reindex of a large workspace can legitimately take long, and log lines around the acquisition make a wait visible.
/// The connection is detached, so closing it, also by dropping a cancelled future, ends the session and releases the lock.
pub(crate) async fn with_reindex_lock<T>(
    ctx: &loco_rs::app::AppContext,
    workspace_id: Uuid,
    work: impl AsyncFnOnce() -> Result<T, crate::YorishiroError>,
) -> Result<T, crate::YorishiroError> {
    let lock = if let Some(pool) = crate::db::reindex_lock_pool(ctx)? {
        let key = format!("embedding-reindex:{workspace_id}");
        tracing::info!(%key, "waiting for workspace reindex lock");
        let conn = crate::db::postgres_session_lock(&pool, &key, true)
            .await
            .map_err(|err| {
                crate::YorishiroError::Internal(
                    format!("failed to acquire workspace lock: {err}").into(),
                )
            })?;
        tracing::info!(%key, "acquired workspace reindex lock");
        conn
    } else {
        None
    };
    let outcome = work().await;
    if let Some(conn) = lock
        && let Err(error) = conn.close().await
    {
        tracing::error!(%error, "failed to close reindex lock connection");
    }
    outcome
}
