//! `src/lib.rs` composes these contributions with the base application.
//! Plan-based quotas, worker and embedding lookups, route, worker, MCP tool and task registration, and seeding are overlaid here.

use std::sync::Arc;

use loco_rs::prelude::async_trait;
use loco_rs::{Result, app::AppContext, task::Tasks};

use crate::app::RouteMounts;
use crate::controllers::mcp::McpToolSet;
use crate::data::tenant_policy::DEFAULT_TENANT_CAP;
use crate::edition::ee::controllers;
use crate::edition::ee::controllers::middleware::edition;
use crate::workers::registry::WorkerRegistry;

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

pub(crate) async fn workspace_embedding_provider(
    ctx: &AppContext,
    workspace_id: uuid::Uuid,
) -> std::result::Result<
    Option<Arc<dyn crate::services::embedding::EmbeddingProvider>>,
    crate::YorishiroError,
> {
    crate::edition::ee::models::workspace_embedding_keys::resolve(ctx, workspace_id).await
}

pub(crate) async fn workspace_embedding_metadata(
    conn: &sea_orm::DatabaseConnection,
    workspace_id: uuid::Uuid,
) -> std::result::Result<Option<crate::services::embedding::EmbeddingMetadata>, crate::YorishiroError>
{
    crate::edition::ee::models::workspace_embedding_keys::metadata(conn, workspace_id).await
}

pub(crate) fn tenant_creation_cap(
    configured: i32,
    ctx: &AppContext,
) -> impl Fn() -> Option<i32> + Send + Sync + 'static {
    let store = ctx.shared_store.clone();
    let licensed = move || {
        store
            .get::<Arc<edition::LicenceState>>()
            .is_some_and(|state| state.is_active())
    };
    if !licensed() && configured != DEFAULT_TENANT_CAP {
        tracing::warn!(
            "YORISHIRO_MAX_TENANTS is ignored without a valid enterprise licence; enforcing one tenant"
        );
    }
    move || tenant_cap_for_licence(configured, licensed())
}

pub(crate) fn tenant_cap_for_licence(configured: i32, licensed: bool) -> Option<i32> {
    if licensed {
        (configured > 0).then_some(configured)
    } else {
        Some(DEFAULT_TENANT_CAP)
    }
}

pub(crate) fn compose_context(ctx: &AppContext) -> Result<()> {
    let reindex: Arc<dyn crate::workers::reindex::ReindexStrategy> =
        Arc::new(crate::edition::ee::workers::reindex::PartitionedReindex);
    ctx.shared_store.insert(reindex);
    let quotas: Arc<dyn crate::data::quotas::QuotaPolicy> = Arc::new(PlanQuotas);
    ctx.shared_store.insert(quotas);
    crate::edition::ee::initializers::queue::install(ctx)?;
    crate::edition::ee::initializers::licence::install(ctx);
    Ok(())
}

/// The enterprise worker hook; no enterprise-only worker exists today.
pub(crate) const fn workers(registry: WorkerRegistry) -> WorkerRegistry {
    registry
}

/// Adds route groups after the base routes and applies the licence requirement declared by each group.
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
        let routes = if routes.requires_licence() {
            routes.layer(gate.clone())
        } else {
            routes
        };
        mounts.mount(routes);
    }
    mounts
        .guard_credentials("/auth/oauth/authorize")
        .guard_credentials("/auth/oauth/callback");
}

pub(crate) fn mcp_tools(tools: McpToolSet) -> McpToolSet {
    tools.extend(
        controllers::mcp::tool_router(),
        controllers::mcp::tool_policy(),
    )
}

/// Registers enterprise tasks after the base tasks, preserving task-list order.
pub(crate) fn register_tasks(tasks: &mut Tasks) {
    tasks.register(crate::edition::ee::tasks::seed_official_templates::SeedOfficialTemplates);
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

/// Publishes the official templates as marketplace listings when a process starts, after the migrations.
/// The marketplace is PostgreSQL-only; a failure is logged and does not stop the process, since the listings are not needed to serve requests.
pub(crate) async fn publish_official_templates(ctx: &AppContext) {
    if !crate::db::is_postgres(&ctx.db) {
        return;
    }
    match crate::edition::ee::models::template_templates::seed_official_templates(ctx).await {
        Ok(outcome) => tracing::info!(
            target: "yorishiro::marketplace",
            published = outcome.published.len(),
            updated = outcome.updated.len(),
            unchanged = outcome.unchanged.len(),
            "official templates are published"
        ),
        Err(error) => tracing::error!(
            target: "yorishiro::marketplace",
            %error,
            "publishing the official templates failed; the marketplace has no official listings until `cargo loco task seed_official_templates` succeeds"
        ),
    }
}
