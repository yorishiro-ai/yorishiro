use std::time::Duration;

use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;

use crate::YorishiroError;
use crate::models::access_keys::AuthContext;
use crate::workers::embedding_sync::WorkerClass;
use crate::workers::lifecycle::WorkStatus;
use crate::workers::reindex::{ReindexArgs, ReindexStrategy, note_publication};

use super::super::models::compute_chunks::{self, ReindexPreparation};

const WAITING: WorkStatus = WorkStatus {
    retry_after: Some(Duration::from_secs(5)),
};

/// The enterprise strategy: partitions a tenant-private reindex the base worker would otherwise run whole.
pub(crate) struct PartitionedReindex;

#[async_trait]
impl ReindexStrategy for PartitionedReindex {
    async fn perform(
        &self,
        ctx: &AppContext,
        args: &ReindexArgs,
    ) -> loco_rs::Result<Option<WorkStatus>> {
        if !crate::edition::ee::controllers::middleware::edition::is_active(ctx) {
            return Ok(None);
        }
        perform_partitioned_reindex(ctx, args).await
    }
}

pub(crate) async fn perform_partitioned_reindex(
    ctx: &AppContext,
    args: &ReindexArgs,
) -> loco_rs::Result<Option<WorkStatus>> {
    let (Some(parent), Some(invoker)) = (args.lifecycle_id, &args.actor) else {
        return Ok(None);
    };
    if args.startup || args.worker_class != WorkerClass::TenantPrivate {
        return Ok(None);
    }
    let actor = AuthContext {
        access_key_id: invoker.access_key_id,
        tenant_id: invoker.tenant_id,
        workspace_id: Some(args.workspace_id),
        user_id: invoker.user_id,
    };
    match run(ctx, &actor, parent).await {
        Ok(WorkStatus { retry_after: None }) => {
            note_publication(ctx, args.workspace_id)
                .await
                .map_err(loco_rs::Error::wrap)?;
            Ok(Some(WorkStatus::COMPLETE))
        }
        // The next attempt prepares a fresh snapshot if a write invalidates this one.
        Err(YorishiroError::Conflict { .. }) => Ok(Some(WAITING)),
        result => result.map(Some).map_err(loco_rs::Error::wrap),
    }
}

async fn run(
    ctx: &AppContext,
    actor: &AuthContext,
    parent: uuid::Uuid,
) -> Result<WorkStatus, YorishiroError> {
    match compute_chunks::prepare_worker_reindex(ctx, actor, parent).await? {
        ReindexPreparation::Waiting => return Ok(WAITING),
        ReindexPreparation::Published => return Ok(WorkStatus::COMPLETE),
        ReindexPreparation::Ready(chunks) => {
            for id in chunks {
                compute_chunks::try_reindex_fallback(ctx, actor, id).await?;
            }
        }
    }
    if compute_chunks::publish_reindex(ctx, actor, parent).await? {
        Ok(WorkStatus::COMPLETE)
    } else {
        Ok(WAITING)
    }
}
