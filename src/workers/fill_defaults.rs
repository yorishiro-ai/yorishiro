//! Durable schema-default migration, executed by the selected Loco queue provider.

use crate::models::iam::session::WorkspaceSession;
use loco_rs::{app::AppContext, bgworker::BackgroundWorker, prelude::async_trait};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::OptionExt;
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
            || async { self.fill(&args).await.map_err(loco_rs::Error::wrap) },
        )
        .await
    }
}

impl FillDefaultsWorker {
    async fn fill(&self, args: &FillDefaultsArgs) -> Result<(), crate::YorishiroError> {
        let job_id = args
            .lifecycle_id
            .or_internal("fill-defaults lifecycle missing")?;
        job_results::run_once(
            &self.ctx,
            args.actor,
            job_results::JobKind::FillDefaults,
            job_id,
            "fill-defaults",
            crate::models::iam::policy::Action::FillEntityDefaults,
            async |txn| {
                let report = entity_entities::fill_defaults(
                    txn,
                    args.actor.workspace_id,
                    &args.schema_name,
                    job_id,
                    args.actor.user_id,
                )
                .await?;
                for &entity_id in report.updated_tokens.keys() {
                    super::embedding_sync::enqueue_after_write(
                        &self.ctx,
                        args.actor.workspace_id,
                        entity_id,
                        txn,
                    )
                    .await?;
                }
                Ok(serde_json::json!({"schema_name": args.schema_name, "job_id": job_id,
                    "entities_updated": report.entities_updated, "fields_filled": report.fields_filled,
                    (entity_entities::FILL_UNDO_TOKENS): report.updated_tokens}))
            },
        )
        .await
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
