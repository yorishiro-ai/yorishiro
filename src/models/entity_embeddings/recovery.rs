//! Finding the documents whose embedding failed and queueing them again, for callers that cannot read the server log.

use serde::Serialize;
use uuid::Uuid;

use super::results::{FailedEmbedding, count_failed_embeddings, list_failed_embeddings};
use crate::error::YorishiroError;
use crate::models::iam::access::{WorkspaceTarget, read_workspace, select_workspace};
use crate::models::iam::policy::Action;
use crate::models::iam::session::WorkspaceSession;
use crate::models::workspace_workspaces::embedding_revision;

const DEFAULT_PAGE: u64 = 100;
const MAX_PAGE: u64 = 1000;

#[derive(Serialize, schemars::JsonSchema)]
pub struct FailedEmbeddingsPage {
    /// Failures in this workspace, not only those on this page.
    pub total: u64,
    pub failures: Vec<FailedEmbedding>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct RetryFailedEmbeddings {
    /// Jobs queued; each embeds the entity's current content, and a success clears its failure.
    pub queued: u64,
    /// Failures left alone because retrying the same text cannot succeed (a document that is too long, a refused request); pass `include_permanent` to queue them too.
    pub skipped_permanent: u64,
}

pub(crate) async fn list_failures_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    limit: Option<u64>,
    offset: Option<u64>,
) -> Result<FailedEmbeddingsPage, YorishiroError> {
    let workspace_id = read_workspace(&ctx.db, actor, Action::ListEntities).await?;
    let mut selected = actor.clone();
    selected.workspace_id = Some(workspace_id);
    let limit = limit.unwrap_or(DEFAULT_PAGE).clamp(1, MAX_PAGE);
    let offset = offset.unwrap_or(0);
    // One snapshot, so the count and the page describe the same state on PostgreSQL.
    WorkspaceSession::snapshot_read(
        ctx,
        selected,
        WorkspaceTarget::Workspace(workspace_id),
        Action::ListEntities,
        async |session| {
            let txn = session.txn();
            let revision = embedding_revision(txn, workspace_id).await?;
            Ok(FailedEmbeddingsPage {
                total: count_failed_embeddings(txn, workspace_id, revision).await?,
                failures: list_failed_embeddings(txn, workspace_id, revision, limit, offset)
                    .await?,
            })
        },
    )
    .await
}

pub(crate) async fn retry_failures_for_actor(
    ctx: &loco_rs::app::AppContext,
    actor: &crate::models::access_keys::AuthContext,
    include_permanent: bool,
) -> Result<RetryFailedEmbeddings, YorishiroError> {
    let mut selected = actor.clone();
    let workspace_id = select_workspace(&ctx.db, actor, Action::ReindexWorkspace).await?;
    selected.workspace_id = Some(workspace_id);
    let outcome = WorkspaceSession::run(
        ctx,
        selected,
        WorkspaceTarget::Workspace(workspace_id),
        Some(Action::ReindexWorkspace),
        async |session| {
            let txn = session.txn();
            let revision = embedding_revision(txn, workspace_id).await?;
            let mut skipped_permanent = 0;
            let mut retryable_ids: Vec<Uuid> = Vec::new();
            let all = list_failed_embeddings(txn, workspace_id, revision, u64::MAX >> 1, 0).await?;
            for failure in all {
                if include_permanent || failure.retryable {
                    retryable_ids.push(failure.entity_id);
                } else {
                    skipped_permanent += 1;
                }
            }
            let queued = retryable_ids.len() as u64;
            crate::workers::embedding_sync::enqueue_many_after_write(
                ctx,
                workspace_id,
                retryable_ids,
                txn,
            )
            .await?;
            Ok(RetryFailedEmbeddings {
                queued,
                skipped_permanent,
            })
        },
    )
    .await?;
    crate::controllers::middleware::access_log::noted(
        Action::ReindexWorkspace,
        &serde_json::json!({"workspace_id": workspace_id, "queued": outcome.queued, "skipped_permanent": outcome.skipped_permanent, "include_permanent": include_permanent}),
    );
    Ok(outcome)
}
