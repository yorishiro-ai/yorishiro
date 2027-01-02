//! CLI tasks run through `cargo loco task`: maintenance, tenant retirement, embedding resync and credential recovery.

pub(crate) mod delete_due_tenants;
pub mod delete_tenant;
pub mod disable_tenant;
pub(crate) mod enable_tenant;
pub(crate) mod inspect_legacy_keys;
pub(crate) mod inspect_queue_job;
pub mod inspect_tenant_retirement;

pub(crate) mod delete_user;
pub(crate) mod reset_root_password;

pub(crate) mod embedding_index_maintenance;
pub mod purge_audit_events;
pub(crate) mod purge_expired_sessions;
pub mod purge_oauth_clients;
pub(crate) mod purge_query_embeddings;
pub mod purge_queue_lifecycles;
pub mod read_audit_events;
pub(crate) mod recover_worker_dispatches;
pub mod reindex_scheduler;
pub(crate) mod resync_embeddings;

pub(crate) mod cutover_drain_status;
pub(crate) mod cutover_entities;
pub(crate) mod db_load_guard;
pub mod maintenance;
pub(crate) mod maintenance_status;

/// A required UUID argument, with one error shape for every task.
pub(crate) fn uuid_arg(vars: &loco_rs::task::Vars, name: &str) -> loco_rs::Result<uuid::Uuid> {
    vars.cli_arg(name)?.parse().map_err(|_| {
        crate::YorishiroError::invalid_input(
            format!("{name} is not a valid UUID"),
            format!("{name} must be a UUID"),
        )
        .into()
    })
}

fn tenant_confirmation(vars: &loco_rs::task::Vars) -> loco_rs::Result<(uuid::Uuid, uuid::Uuid)> {
    Ok((
        uuid_arg(vars, "tenant_id")?,
        uuid_arg(vars, "confirmed_tenant_id")?,
    ))
}

pub(crate) struct Audited<T> {
    task: T,
    identity: crate::models::api_events::TrailIdentity,
    read_only: bool,
}

impl<T> Audited<T> {
    pub(crate) const fn service(task: T) -> Self {
        Self {
            task,
            identity: crate::models::api_events::TrailIdentity::Service,
            read_only: false,
        }
    }

    pub(crate) const fn operator(task: T) -> Self {
        Self {
            task,
            identity: crate::models::api_events::TrailIdentity::Operator,
            read_only: false,
        }
    }

    pub(crate) const fn reading(mut self) -> Self {
        self.read_only = true;
        self
    }
}

#[loco_rs::prelude::async_trait]
impl<T: loco_rs::task::Task> loco_rs::task::Task for Audited<T> {
    fn task(&self) -> loco_rs::task::TaskInfo {
        self.task.task()
    }

    async fn run(
        &self,
        ctx: &loco_rs::app::AppContext,
        vars: &loco_rs::task::Vars,
    ) -> loco_rs::Result<()> {
        // Scheduled runs hold a named lock, so a second scheduler or an overlapping tick skips instead of doubling the work.
        let lock = if self.identity == crate::models::api_events::TrailIdentity::Service {
            let txn = sea_orm::TransactionTrait::begin(&ctx.db)
                .await
                .map_err(loco_rs::Error::wrap)?;
            let name = self.task.task().name;
            if !crate::db::try_lock_for_update(&txn, &format!("task:{name}"))
                .await
                .map_err(loco_rs::Error::wrap)?
            {
                tracing::info!(task = %name, "another run holds this task's lock; skipping");
                return Ok(());
            }
            Some(txn)
        } else {
            None
        };
        let run = crate::models::api_events::TaskRun::new(
            &ctx.db,
            &self.task.task().name,
            self.identity,
            self.read_only,
            &vars.cli,
        )
        .await
        .map_err(loco_rs::Error::wrap)?;
        // A run that changes something is refused when its start cannot be recorded, as a request is.
        run.started(&ctx.db).await.map_err(loco_rs::Error::wrap)?;
        let started = std::time::Instant::now();
        let result = self.task.run(ctx, vars).await;
        if let Some(txn) = lock {
            txn.commit().await.map_err(loco_rs::Error::wrap)?;
        }
        let recorded = run
            .completed(
                &ctx.db,
                result.as_ref().err(),
                i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
            )
            .await;
        // The task's own error is returned first, so a lost record would otherwise go unreported.
        if let Err(error) = &recorded {
            tracing::error!(%error, "the task run could not be recorded");
        }
        // A run the trail cannot show is an error, even when the task itself succeeded.
        result.and_then(|()| recorded.map_err(loco_rs::Error::wrap))
    }
}
