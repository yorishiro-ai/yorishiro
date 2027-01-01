//! `src/lib.rs` composes these contributions with the base application.
//! Plan-based quotas, worker and embedding lookups, route, worker, MCP tool and task registration, and seeding are overlaid here.

use std::sync::{Arc, Weak};

use loco_rs::prelude::async_trait;
use loco_rs::{
    Result,
    app::{AppContext, SharedStore},
    task::Tasks,
};

use crate::app::RouteMounts;
use crate::controllers::mcp::McpToolSet;
use crate::data::tenant_policy::{DEFAULT_TENANT_CAP, TenantPolicy};
use crate::edition::ee::controllers;
use crate::edition::ee::controllers::middleware::edition;

/// Plan-based quotas: the tenant's plan caps, unless plan policies are disabled.
struct PlanQuotas;

#[async_trait]
impl crate::data::quotas::QuotaPolicy for PlanQuotas {
    async fn quotas(
        &self,
        ctx: &AppContext,
        tenant_id: uuid::Uuid,
    ) -> std::result::Result<crate::data::quotas::Quotas, crate::YorishiroError> {
        use crate::edition::ee::data::plan::{Plan, PlanPolicy};
        if PlanPolicy::current(ctx)? == PlanPolicy::Disabled {
            return Ok(crate::data::quotas::Quotas::default());
        }
        let plan = Plan::for_tenant(ctx, tenant_id).await?;
        let caps = plan.caps();
        Ok(crate::data::quotas::Quotas {
            workspaces: caps.max_workspaces,
            entities: caps.default_max_entities,
        })
    }
}

pub(crate) fn compose_context(ctx: &AppContext) -> Result<()> {
    // First, since what follows depends on whether a licence is active.
    crate::edition::ee::initializers::licence::install(ctx);
    let reindex: Arc<dyn crate::workers::reindex::ReindexStrategy> =
        Arc::new(crate::edition::ee::workers::reindex::PartitionedReindex);
    ctx.shared_store.insert(reindex);
    let quotas: Arc<dyn crate::data::quotas::QuotaPolicy> = Arc::new(PlanQuotas);
    ctx.shared_store.insert(quotas);
    let embedding: Arc<dyn crate::models::workspace_embedding_keys::WorkspaceEmbeddingResolver> =
        Arc::new(crate::edition::ee::models::workspace_embedding_keys::StoredEmbeddingKeys);
    ctx.shared_store.insert(embedding);
    let worker_class: Arc<dyn crate::workers::target::WorkerClassResolver> = Arc::new(
        crate::edition::ee::models::workspace_worker_classes::AssignedWorkerClass(Arc::downgrade(
            &ctx.shared_store,
        )),
    );
    ctx.shared_store.insert(worker_class);
    controllers::openapi::swagger::install(ctx);
    crate::edition::ee::models::template_templates::install_sharing(ctx);
    crate::edition::ee::initializers::queue::install(ctx)?;
    let settings = crate::data::settings::configured(ctx)?;
    let tenants: Arc<dyn TenantPolicy> =
        Arc::new(LicensedTenantPolicy::new(settings.max_tenants, ctx));
    ctx.shared_store.insert(tenants);
    Ok(())
}

/// The configured tenant cap while a licence is active, and one tenant otherwise.
struct LicensedTenantPolicy {
    configured: i32,
    /// The policy is stored in the shared store, so a strong reference would keep the store alive.
    store: Weak<SharedStore>,
}

impl LicensedTenantPolicy {
    fn new(configured: i32, ctx: &AppContext) -> Self {
        if !edition::is_active(ctx) && configured != DEFAULT_TENANT_CAP {
            tracing::warn!(
                "YORISHIRO_MAX_TENANTS is ignored without a valid enterprise licence; enforcing one tenant"
            );
        }
        Self {
            configured,
            store: Arc::downgrade(&ctx.shared_store),
        }
    }
}

impl TenantPolicy for LicensedTenantPolicy {
    fn cap(&self) -> Option<i32> {
        if edition::active_in_weak(&self.store) {
            (self.configured > 0).then_some(self.configured)
        } else {
            Some(DEFAULT_TENANT_CAP)
        }
    }
}

/// Adds the enterprise initializers after the base ones.
pub(crate) fn initializers(
    mut base: Vec<Box<dyn loco_rs::app::Initializer>>,
) -> Vec<Box<dyn loco_rs::app::Initializer>> {
    base.push(Box::new(
        crate::edition::ee::initializers::official_templates::PublishOfficialTemplates,
    ));
    base
}

/// Adds the enterprise route groups after the base routes, every one behind the licence gate.
pub(crate) fn mount_routes(mounts: &mut RouteMounts, ctx: &AppContext) {
    let gate = axum::middleware::from_fn_with_state(ctx.clone(), edition::licence_gate);
    for routes in [
        controllers::compute::routes(),
        controllers::embedding::routes(),
        controllers::entity_columns::routes(),
        controllers::marketplace::routes(),
        controllers::oauth::routes(),
        controllers::origin::routes(),
        controllers::schema_forks::routes(),
        controllers::stripe::routes(),
        controllers::worker_class::routes(),
    ] {
        mounts.mount(routes.layer(gate.clone()));
    }
    mounts.mount(controllers::embedding::removal_routes());
    mounts
        .guard_credentials("/auth/oauth/authorize")
        .guard_credentials("/auth/oauth/callback");
}

pub(crate) fn mcp_tools(tools: McpToolSet) -> McpToolSet {
    tools.with_policy(controllers::mcp::tool_policy())
}

/// Registers enterprise tasks after the base tasks, preserving task-list order.
pub(crate) fn register_tasks(tasks: &mut Tasks) {
    tasks.register(crate::tasks::Audited::operator(
        crate::edition::ee::tasks::seed_official_templates::SeedOfficialTemplates,
    ));
    tasks.register(
        crate::tasks::Audited::operator(
            crate::edition::ee::tasks::inspect_credit_reservations::InspectCreditReservations,
        )
        .reading(),
    );
    tasks.register(
        crate::tasks::Audited::operator(
            crate::edition::ee::tasks::inspect_compute_node::InspectComputeNode,
        )
        .reading(),
    );
    // tasks-inject (do not remove)
}
