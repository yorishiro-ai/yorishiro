//! Durable schema-default migration, executed by the selected Loco queue provider.

use crate::models::iam::session::WorkspaceSession;
use loco_rs::{app::AppContext, bgworker::BackgroundWorker, prelude::async_trait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::{entity_entities, job_results};
use crate::workers::{
    dispatch::{JobSpec, dispatch_job},
    embedding_sync::WorkerClass,
};

#[derive(Clone, Serialize, Deserialize)]
pub struct FillDefaultsArgs {
    pub(crate) lifecycle_id: Option<Uuid>,
    actor: job_results::JobActor,
    pub(crate) schema_name: String,
    pub(crate) worker_class: WorkerClass,
}

pub struct FillDefaultsWorker {
    ctx: AppContext,
}

#[async_trait]
impl BackgroundWorker<FillDefaultsArgs> for FillDefaultsWorker {
    fn build(ctx: &AppContext) -> Self {
        Self { ctx: ctx.clone() }
    }

    async fn perform(&self, args: FillDefaultsArgs) -> loco_rs::Result<()> {
        crate::workers::lifecycle::perform_with_terminal_lifecycle(
            &self.ctx,
            args.lifecycle_id,
            args.worker_class,
            args.actor.workspace_id,
            Self::class_name(),
            || self.fill(&args),
        )
        .await
    }
}

impl FillDefaultsWorker {
    async fn fill(&self, args: &FillDefaultsArgs) -> loco_rs::Result<()> {
        let job_id = args
            .lifecycle_id
            .ok_or_else(|| loco_rs::Error::Message("fill-defaults lifecycle missing".into()))?;
        // Keep control-plane authorization fenced until the workspace mutation commits.
        let authorization = crate::db::begin_authorization(&self.ctx.db).await?;
        let txn = crate::db::begin_workspace_write(
            &self.ctx,
            args.actor.tenant_id,
            args.actor.workspace_id,
        )
        .await
        .map_err(loco_rs::Error::wrap)?;
        crate::db::lock_for_update(&txn, &format!("fill-defaults:{job_id}"))
            .await
            .map_err(loco_rs::Error::wrap)?;
        if job_results::job_completed(
            &txn,
            args.actor.workspace_id,
            job_id,
            job_results::JobKind::FillDefaults,
        )
        .await
        .map_err(loco_rs::Error::wrap)?
        {
            txn.commit().await?;
            return Ok(());
        }
        crate::models::iam::access::require_iam_action(
            authorization.as_ref().unwrap_or(&txn),
            &args.actor.auth_context(),
            crate::models::iam::policy::Action::FillEntityDefaults,
            crate::models::iam::policy::Resource::Workspace {
                tenant_id: args.actor.tenant_id,
                workspace_id: args.actor.workspace_id,
            },
        )
        .await
        .map_err(loco_rs::Error::wrap)?;
        let report = entity_entities::fill_defaults(
            &txn,
            args.actor.workspace_id,
            &args.schema_name,
            job_id,
            args.actor.user_id,
        )
        .await
        .map_err(loco_rs::Error::wrap)?;
        for &entity_id in report.updated_tokens.keys() {
            super::embedding_sync::enqueue_after_write(
                &self.ctx,
                args.actor.workspace_id,
                entity_id,
                &txn,
            )
            .await
            .map_err(loco_rs::Error::wrap)?;
        }
        job_results::record(
            &txn,
            args.actor,
            job_results::JobKind::FillDefaults,
            serde_json::json!({"schema_name": args.schema_name, "job_id": job_id,
                "entities_updated": report.entities_updated, "fields_filled": report.fields_filled,
                (entity_entities::FILL_UNDO_TOKENS): report.updated_tokens}),
        )
        .await
        .map_err(loco_rs::Error::wrap)?;
        txn.commit().await?;
        if let Some(authorization) = authorization {
            authorization.commit().await?;
        }
        Ok(())
    }
}

pub(crate) async fn enqueue_for_actor(
    ctx: &AppContext,
    actor: crate::models::access_keys::AuthContext,
    schema_name: String,
) -> Result<Uuid, crate::YorishiroError> {
    use crate::error::ResultExt;
    use crate::models::iam::{access::WorkspaceTarget, policy::Action};
    let action = Action::FillEntityDefaults;
    WorkspaceSession::run(
        ctx,
        actor,
        WorkspaceTarget::Permission(action),
        Some(action),
        async |session| {
            let txn = session.txn();
            let auth = &session.ctx;
            let workspace_id = session.workspace_id()?;
            // Validate against the caller's scoped transaction before accepting a durable request.
            crate::models::schema_schemas::get_active_schema(txn, workspace_id, &schema_name)
                .await?;
            let worker_class =
                crate::workers::target::resolve_worker_class(ctx, workspace_id).await?;
            let args = FillDefaultsArgs {
                lifecycle_id: None,
                actor: job_results::JobActor::from_auth(auth)?,
                schema_name,
                worker_class,
            };
            let id = dispatch_job(
                ctx,
                JobSpec {
                    job_name: "fill_defaults",
                    workspace_id,
                    class: worker_class,
                    worker_name: FillDefaultsWorker::class_name(),
                    dispatch_payload: serde_json::to_value(args).internal()?,
                    use_queue_concurrency: true,
                },
                Some(txn),
            )
            .await
            .internal()?;
            id.parse()
                .map_err(|error| crate::YorishiroError::Internal(Box::new(error)))
        },
    )
    .await
}
