//! Proposal confirmation runs on the configured Loco provider.

use crate::error::OptionExt;
use loco_rs::{app::AppContext, bgworker::BackgroundWorker, prelude::async_trait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::{
    access_keys::AuthContext,
    job_results::{self, JobActor, JobKind},
};
use crate::workers::{
    dispatch::{JobSpec, dispatch_job},
    embedding_sync::WorkerClass,
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ConfirmProposalsArgs {
    lifecycle_id: Option<Uuid>,
    actor: JobActor,
    inference_job_id: Uuid,
    worker_class: WorkerClass,
}

pub(crate) struct ConfirmProposalsWorker {
    ctx: AppContext,
}

#[async_trait]
impl BackgroundWorker<ConfirmProposalsArgs> for ConfirmProposalsWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: ConfirmProposalsArgs) -> loco_rs::Result<()> {
        crate::workers::lifecycle::perform_with_terminal_lifecycle(
            &self.ctx,
            args.lifecycle_id,
            args.worker_class,
            args.actor.workspace_id,
            Self::class_name(),
            || async { self.confirm(&args).await.map_err(loco_rs::Error::wrap) },
        )
        .await
    }
}

impl ConfirmProposalsWorker {
    async fn confirm(&self, args: &ConfirmProposalsArgs) -> Result<(), YorishiroError> {
        let id = args
            .lifecycle_id
            .or_internal("confirmation lifecycle missing")?;
        let txn = crate::db::begin_workspace_write(
            &self.ctx,
            args.actor.tenant_id,
            args.actor.workspace_id,
        )
        .await?;
        crate::db::lock_for_update(&txn, &format!("confirm-proposals:{id}"))
            .await
            .internal()?;
        let mut authorization = None;
        if !job_results::job_completed(
            &txn,
            args.actor.workspace_id,
            id,
            JobKind::BackgroundJobCompleted,
        )
        .await?
        {
            authorization = crate::ee::models::iam::access::authorize_job_actor(
                &txn,
                &self.ctx.db,
                &args.actor,
                crate::models::iam::policy::Action::ConfirmInferenceProposals,
            )
            .await?;
            let report = crate::edition::ee::models::inference_proposals::confirm(
                &txn,
                args.actor.workspace_id,
                args.inference_job_id,
                args.actor.user_id,
            )
            .await?;
            if !report.written_tokens.is_empty() {
                // Undo is requested with the inference job id and looks these up as it does a fill's.
                job_results::record(&txn, args.actor, JobKind::FillDefaults, serde_json::json!({"job_id": args.inference_job_id, (crate::models::entity_entities::FILL_UNDO_TOKENS): report.written_tokens})).await?;
            }
            job_results::record(&txn, args.actor, JobKind::BackgroundJobCompleted, serde_json::json!({"job_id": id, "inference_job_id": args.inference_job_id, "confirmed": report.confirmed, "stale": report.stale, "invalid": report.invalid})).await?;
        }
        txn.commit().await.internal()?;
        if let Some(authorization) = authorization {
            authorization.commit().await.internal()?;
        }
        Ok(())
    }
}

pub(crate) async fn enqueue(
    ctx: &AppContext,
    auth: &AuthContext,
    inference_job_id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let txn =
        crate::db::begin_workspace_write(ctx, auth.tenant_id, auth.require_workspace()?).await?;
    let authorization = crate::ee::models::iam::access::authorize_job_actor(
        &txn,
        &ctx.db,
        &JobActor::from_auth(auth)?,
        crate::models::iam::policy::Action::ConfirmInferenceProposals,
    )
    .await?;
    crate::edition::ee::models::inference_jobs::workspace_job(
        &txn,
        auth.require_workspace()?,
        inference_job_id,
    )
    .await?;
    crate::edition::ee::models::inference_proposals::require_completed_job(
        &txn,
        auth.require_workspace()?,
        inference_job_id,
    )
    .await?;
    let worker_class =
        crate::workers::target::resolve_worker_class(ctx, auth.require_workspace()?).await?;
    let args = ConfirmProposalsArgs {
        lifecycle_id: None,
        actor: JobActor::from_auth(auth)?,
        inference_job_id,
        worker_class,
    };
    let id = dispatch_job(
        ctx,
        JobSpec {
            job_name: "confirm_proposals",
            workspace_id: auth.require_workspace()?,
            class: worker_class,
            worker_name: ConfirmProposalsWorker::class_name(),
            dispatch_payload: serde_json::to_value(args).internal()?,
            use_queue_concurrency: true,
        },
        Some(&txn),
    )
    .await
    .internal()?;
    txn.commit().await.internal()?;
    if let Some(authorization) = authorization {
        authorization.commit().await.internal()?;
    }
    id.parse().internal()
}
