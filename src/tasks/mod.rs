//! CLI tasks run through `cargo loco task`: maintenance, tenant retirement, embedding resync and credential recovery.

pub(crate) mod delete_due_tenants;
pub mod delete_tenant;
pub mod disable_tenant;
pub(crate) mod inspect_queue_job;
pub mod inspect_tenant_retirement;

pub(crate) mod delete_user;
pub(crate) mod reset_root_password;

pub(crate) mod embedding_index_maintenance;
pub mod purge_audit_events;
pub(crate) mod purge_expired_sessions;
pub(crate) mod purge_query_embeddings;
pub mod read_audit_events;
pub(crate) mod recover_worker_dispatches;
pub mod reindex_scheduler;
pub(crate) mod resync_embeddings;

pub(crate) mod cutover_drain_status;
pub(crate) mod cutover_entities;
pub(crate) mod db_load_guard;
pub mod maintenance;
pub(crate) mod maintenance_status;

fn tenant_confirmation(vars: &loco_rs::task::Vars) -> loco_rs::Result<(uuid::Uuid, uuid::Uuid)> {
    let parse = |name: &str| -> loco_rs::Result<uuid::Uuid> {
        vars.cli_arg(name)?.parse::<uuid::Uuid>().map_err(|_| {
            crate::YorishiroError::ValidationFailed {
                message: format!("{name} is not a valid UUID"),
                details: vec![],
                hint: "provide matching tenant_id and confirmed_tenant_id UUIDs".into(),
            }
            .into()
        })
    };
    Ok((parse("tenant_id")?, parse("confirmed_tenant_id")?))
}

pub(crate) struct Audited<T> {
    task: T,
    identity_type: &'static str,
    read_only: bool,
}

impl<T> Audited<T> {
    pub(crate) const fn service(task: T) -> Self {
        Self {
            task,
            identity_type: "service",
            read_only: false,
        }
    }

    pub(crate) const fn operator(task: T) -> Self {
        Self {
            task,
            identity_type: "operator",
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
        let lock = if self.identity_type == "service" {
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
        let started = std::time::Instant::now();
        let result = self.task.run(ctx, vars).await;
        if let Some(txn) = lock {
            txn.commit().await.map_err(loco_rs::Error::wrap)?;
        }
        let recorded = crate::models::api_events::record_task(
            &ctx.db,
            &self.task.task().name,
            self.identity_type,
            self.read_only,
            result.as_ref().err(),
            i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        )
        .await;
        // A run the trail cannot show is an error, even when the task itself succeeded.
        result.and_then(|()| recorded.map_err(loco_rs::Error::wrap))
    }
}
