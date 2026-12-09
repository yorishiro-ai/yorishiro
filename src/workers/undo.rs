//! Snapshot restoration runs on the configured Loco queue, not the request task.

use crate::error::OptionExt;
use crate::models::iam::session::WorkspaceSession;
use loco_rs::{app::AppContext, bgworker::BackgroundWorker, prelude::async_trait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ResultExt, YorishiroError};
use crate::models::{access_keys::AuthContext, entity_entities, job_results};
use crate::workers::{
    dispatch::{JobSpec, dispatch_job},
    embedding_sync::WorkerClass,
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct UndoArgs {
    lifecycle_id: Option<Uuid>,
    actor: job_results::JobActor,
    snapshot_job_id: Uuid,
    worker_class: WorkerClass,
}

pub(crate) struct UndoWorker {
    ctx: AppContext,
}

#[async_trait]
impl BackgroundWorker<UndoArgs> for UndoWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: UndoArgs) -> loco_rs::Result<()> {
        super::lifecycle::perform_with_terminal_lifecycle(
            &self.ctx,
            args.lifecycle_id,
            args.worker_class,
            args.actor.workspace_id,
            Self::class_name(),
            || async { self.restore(&args).await.map_err(loco_rs::Error::wrap) },
        )
        .await
    }
}

impl UndoWorker {
    async fn restore(&self, args: &UndoArgs) -> Result<(), YorishiroError> {
        let id = args.lifecycle_id.or_internal("undo lifecycle missing")?;
        job_results::run_once(
            &self.ctx,
            args.actor,
            job_results::JobKind::UndoMigrationJob,
            id,
            super::job_name::UNDO,
            crate::models::iam::policy::Action::UndoMigrationJob,
            async |txn| {
                let report =
                    entity_entities::undo_job(txn, args.actor.workspace_id, args.snapshot_job_id)
                        .await?;
                for &entity_id in &report.restored_ids {
                    super::embedding_sync::enqueue_after_write(
                        &self.ctx,
                        args.actor.workspace_id,
                        entity_id,
                        txn,
                    )
                    .await?;
                }
                Ok(
                    serde_json::json!({"job_id": id, "snapshot_job_id": args.snapshot_job_id,
                    "restored": report.restored, "missing": report.missing,
                    "changed_since_job": report.changed_since_job}),
                )
            },
        )
        .await
    }
}

pub(crate) async fn enqueue_for_actor(
    ctx: &AppContext,
    actor: AuthContext,
    snapshot_job_id: Uuid,
) -> Result<Uuid, YorishiroError> {
    WorkspaceSession::run(
        ctx,
        actor,
        crate::models::iam::access::WorkspaceTarget::SnapshotJob(snapshot_job_id),
        None,
        async |session| enqueue(ctx, session.txn(), &session.ctx, snapshot_job_id).await,
    )
    .await
}

pub(crate) async fn enqueue(
    ctx: &AppContext,
    txn: &sea_orm::DatabaseTransaction,
    auth: &AuthContext,
    snapshot_job_id: Uuid,
) -> Result<Uuid, YorishiroError> {
    let authorization = crate::db::begin_authorization(&ctx.db).await.internal()?;
    crate::models::iam::access::require_iam_action(
        authorization.as_ref().unwrap_or(txn),
        auth,
        crate::models::iam::policy::Action::UndoMigrationJob,
        crate::models::iam::policy::Resource::Workspace {
            tenant_id: auth.tenant_id,
            workspace_id: auth.require_workspace()?,
        },
    )
    .await?;
    entity_entities::require_job_snapshots(txn, auth.require_workspace()?, snapshot_job_id).await?;
    let worker_class =
        crate::workers::target::resolve_worker_class(ctx, auth.require_workspace()?).await?;
    let args = UndoArgs {
        lifecycle_id: None,
        actor: job_results::JobActor::from_auth(auth)?,
        snapshot_job_id,
        worker_class,
    };
    let id = dispatch_job(
        ctx,
        JobSpec {
            job_name: super::job_name::UNDO,
            workspace_id: auth.require_workspace()?,
            class: worker_class,
            worker_name: UndoWorker::class_name(),
            dispatch_payload: serde_json::to_value(args).internal()?,
            use_queue_concurrency: true,
        },
        Some(txn),
    )
    .await
    .internal()?;
    if let Some(authorization) = authorization {
        authorization.commit().await.internal()?;
    }
    id.parse().internal()
}
