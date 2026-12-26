//! The application: the single Loco `Hooks` implementation and the wiring it uses.
//!
//! [`App`] is the type Loco boots. Its `Hooks` methods keep the base behaviour in this module and take whatever the compiled edition contributes from [`crate::edition`].
//! Nothing here knows which editions exist: the types this module hands out (`RouteMounts`, [`crate::workers::registry::WorkerRegistry`], [`McpToolSet`]) are how an edition adds to the base.

use std::path::Path;

use loco_rs::{
    Result,
    app::{AppContext, Hooks, Initializer},
    bgworker::Queue,
    boot::{BootResult, StartMode, create_app},
    config::Config,
    controller::AppRoutes,
    environment::Environment,
    prelude::async_trait,
    task::Tasks,
};
use migration::Migrator;

use crate::controllers;
use crate::controllers::mcp::McpToolSet;
use crate::controllers::middleware::access_log::WritesOnRead;
use crate::initializers;
use crate::tasks;

/// The Yorishiro application, as Loco boots it.
pub struct App;

#[async_trait]
impl Hooks for App {
    fn app_name() -> &'static str {
        env!("CARGO_CRATE_NAME")
    }

    async fn load_config(env: &Environment) -> Result<Config> {
        crate::data::config::load(env)
    }

    fn app_version() -> String {
        format!(
            "{} ({})",
            env!("CARGO_PKG_VERSION"),
            option_env!("BUILD_SHA")
                .or(option_env!("GITHUB_SHA"))
                .unwrap_or("dev")
        )
    }

    fn configure_start(mode: &StartMode, config: &mut Config) -> Result<()> {
        crate::workers::start::configure(config, mode)
    }

    async fn boot(
        mode: StartMode,
        environment: &Environment,
        config: Config,
    ) -> Result<BootResult> {
        // Register sqlite-vec for the test harness path (the test binary never runs main.rs).
        // The call site in main.rs already covers all CLI subcommands.
        crate::db::register_sqlite_extensions();
        Box::pin(create_app::<Self, Migrator>(mode, environment, config)).await
    }

    async fn initializers(_ctx: &AppContext) -> Result<Vec<Box<dyn Initializer>>> {
        Ok(crate::edition::initializers(vec![Box::new(
            initializers::db_load_guard::LoadGuard,
        )]))
    }

    async fn before_run(ctx: &AppContext) -> Result<()> {
        for advisory in crate::data::config::topology_advisories(&ctx.config) {
            tracing::warn!("{advisory}");
        }
        // The templates are not needed to serve a request, so a failure is logged and the process starts.
        match crate::models::template_templates::seed_official_library(&ctx.db).await {
            Ok(templates) => tracing::info!(
                target: "yorishiro::templates",
                count = templates.len(),
                "official templates are in the library"
            ),
            Err(error) => tracing::error!(
                target: "yorishiro::templates",
                %error,
                "writing the official templates into the library failed; tenants see no official templates until a start succeeds"
            ),
        }
        Ok(())
    }

    async fn after_context(ctx: AppContext) -> Result<AppContext> {
        initializers::database::install(&ctx).await?;
        initializers::credentials::install(&ctx)?;
        let ctx = install_services(ctx)?;
        initializers::queue::install(&ctx);
        ctx.shared_store
            .insert(crate::data::quotas::default_policy());
        ctx.shared_store
            .insert(crate::workers::target::default_resolver());
        ctx.shared_store.insert(std::sync::Arc::new(
            crate::workers::registry::WorkerRegistry::community(),
        ));
        let settings = crate::data::settings::configured(&ctx)?;
        let tenants: std::sync::Arc<dyn crate::data::tenant_policy::TenantPolicy> =
            std::sync::Arc::new(crate::data::tenant_policy::SingleTenantPolicy::new(
                settings.max_tenants,
            ));
        ctx.shared_store.insert(tenants);
        crate::edition::compose_context(&ctx)?;
        Ok(ctx)
    }

    fn routes(ctx: &AppContext) -> AppRoutes {
        let mut mounts = RouteMounts::community();
        crate::edition::mount_routes(&mut mounts, ctx);
        mounts.finish(ctx)
    }

    async fn after_routes(router: axum::Router, ctx: &AppContext) -> Result<axum::Router> {
        mount_router(
            router,
            ctx,
            crate::edition::mcp_tools(McpToolSet::community()),
        )
    }

    fn middlewares(
        ctx: &AppContext,
    ) -> Vec<Box<dyn loco_rs::controller::middleware::MiddlewareLayer>> {
        use loco_rs::controller::middleware::{MiddlewareStackExt, default_middleware_stack};

        // Apply these after the MCP transport is mounted so they cover REST and MCP.
        let mut stack = default_middleware_stack(ctx);
        stack.delete("cors").delete("logger").delete("request_id");
        stack
    }

    async fn connect_workers(ctx: &AppContext, queue: &Queue) -> Result<()> {
        let settings = crate::data::settings::configured(ctx)?;
        let role = settings.consumer_role;
        tracing::info!(
            role = if role == crate::data::settings::ConsumerRole::Embedding { "embedding" } else { "jobs" },
            queues = ?settings.served_queues(),
            version = env!("CARGO_PKG_VERSION"),
            "worker starting"
        );
        if role == crate::data::settings::ConsumerRole::Embedding {
            initializers::embedding::install_provider(ctx).await?;
        }
        crate::workers::registry::configured(ctx)?
            .connect(ctx, queue, role)
            .await?;
        initializers::queue::start_relay(ctx)?;
        if role == crate::data::settings::ConsumerRole::Embedding {
            crate::workers::startup_reindex::run(ctx).await;
        }
        Ok(())
    }

    fn register_tasks(tasks: &mut Tasks) {
        register_base_tasks(tasks);
        crate::edition::register_tasks(tasks);
    }

    async fn on_shutdown(ctx: &AppContext) {
        initializers::queue::shutdown(ctx).await;
        initializers::db_load_guard::shutdown(ctx).await;
        // Loco drains queue workers after this hook; their contexts keep the pools alive.
    }

    async fn truncate(_ctx: &AppContext) -> Result<()> {
        Ok(())
    }

    async fn seed(ctx: &AppContext, _base_path: &Path) -> Result<()> {
        crate::models::template_templates::seed_official_library(&ctx.db)
            .await
            .map(|_| ())
            .map_err(|error| loco_rs::Error::string(&error.to_string()))
    }
}

/// An edition mounts its own route groups after the base ones, so it adds paths rather than replacing any.
pub(crate) struct RouteMounts {
    app_routes: AppRoutes,
    api: aide::axum::ApiRouter<AppContext>,
    action_paths: Vec<(String, String)>,
    credential_paths: Vec<&'static str>,
    writes_on_read: Vec<String>,
}

#[derive(Clone)]
struct CredentialPaths(Vec<&'static str>);

impl RouteMounts {
    pub(crate) fn community() -> Self {
        let mut mounts = Self {
            app_routes: AppRoutes::with_default_routes(),
            api: aide::axum::ApiRouter::new(),
            action_paths: Vec::new(),
            credential_paths: Vec::new(),
            writes_on_read: Vec::new(),
        };
        mounts
            .guard_credentials("/auth/signup")
            .guard_credentials("/auth/root/login")
            .guard_credentials("/auth/tenant/login")
            .guard_credentials("/auth/web/root/login")
            .guard_credentials("/auth/web/tenant/login")
            .guard_credentials("/auth/cli/approve")
            .guard_credentials("/auth/cli/token")
            .guard_credentials("/auth/mcp/approve")
            .guard_credentials("/auth/mcp/approval-link")
            .guard_credentials("/auth/mcp/approve-link")
            .guard_credentials("/auth/mcp/token")
            .guard_credentials("/auth/mcp/register")
            .guard_credentials("/auth/rest/approve")
            .guard_credentials("/auth/rest/token")
            .guard_credentials("/auth/rest/register")
            .guard_credentials("/auth/token")
            .guard_credentials("/setup");

        mounts.mount(controllers::access_keys::routes());
        mounts.mount(controllers::auth::routes());
        mounts.mount(controllers::entities::routes());
        mounts.mount(controllers::entities::migration_routes());
        mounts.mount(controllers::entities::embedding_failure_routes());
        mounts.mount(controllers::entity_references::routes());
        mounts.mount(controllers::entity_retention::routes());
        mounts.mount(controllers::schema_trials::routes());
        mounts.mount(controllers::export::routes());
        mounts.mount(controllers::import::routes());
        mounts.mount(controllers::iam::routes());
        mounts.mount(controllers::groups::routes());
        mounts.mount(controllers::roles::routes());
        mounts.mount(controllers::policies::routes());
        mounts.mount(controllers::tenants::routes());
        mounts.mount(controllers::relations::routes());
        mounts.mount(controllers::schemas::routes());
        mounts.mount(controllers::search::routes());
        mounts.mount(controllers::setup::routes());
        mounts.mount(controllers::template_library::routes());
        mounts.mount(controllers::caller_identity::routes());
        mounts.mount(controllers::caller_identity::discover_routes());
        mounts.mount(controllers::users::routes());
        mounts.mount(controllers::workspaces::routes());
        mounts
    }

    pub(crate) fn mount(&mut self, routes: controllers::openapi::Routes) -> &mut Self {
        let controllers::openapi::Routes {
            loco: routes,
            api,
            action_paths,
            writes_on_read,
            ..
        } = routes;
        self.writes_on_read.extend(writes_on_read);
        self.api = std::mem::replace(&mut self.api, aide::axum::ApiRouter::new()).merge(api);
        self.action_paths.extend(action_paths);
        let current = std::mem::replace(&mut self.app_routes, AppRoutes::empty());
        self.app_routes = current.add_route(routes);
        self
    }

    pub(crate) fn guard_credentials(&mut self, path: &'static str) -> &mut Self {
        self.credential_paths.push(path);
        self
    }

    pub(crate) fn finish(self, ctx: &AppContext) -> AppRoutes {
        let mut api = aide::openapi::OpenApi::default();
        let _ = self.api.finish_api_with(&mut api, |mut transform| {
            let api = transform.inner_mut();
            controllers::openapi::document_action_paths(api, self.action_paths);
            controllers::openapi::finalize_operation_ids(api);
            controllers::openapi::swagger::describe(transform)
        });
        ctx.shared_store.insert(api);
        ctx.shared_store
            .insert(CredentialPaths(self.credential_paths));
        ctx.shared_store
            .insert(WritesOnRead(self.writes_on_read.into()));
        self.app_routes
    }
}

/// Rate limiting and the maintenance guard are layered here because `/mcp` is mounted here: `Hooks::routes` layers would not cover it.
///
/// `rmcp`'s `StreamableHttpService` is a plain `tower::Service` that `Hooks::routes()` cannot carry, so it is mounted in this hook, which runs after Loco's own routes are built.
pub(crate) fn mount_router(
    router: axum::Router,
    ctx: &AppContext,
    tools: McpToolSet,
) -> Result<axum::Router> {
    let api = ctx
        .shared_store
        .get::<aide::openapi::OpenApi>()
        .ok_or_else(|| loco_rs::Error::Message("OpenAPI document missing".into()))?;
    let tools = tools.with_rest_operations(&api, &router)?;
    let docs_enabled = crate::data::settings::configured(ctx)?.docs_enabled;
    let router = if docs_enabled {
        controllers::openapi::swagger::mount(router, ctx, api)
    } else {
        router
    };
    let router = controllers::mcp::mount(router, ctx, move |ctx| tools.server(ctx));
    let credential_paths = ctx
        .shared_store
        .get::<CredentialPaths>()
        .ok_or_else(|| loco_rs::Error::Message("credential paths missing".into()))?;
    let router = initializers::rate_limit::after_routes(router, ctx, &credential_paths.0)?;
    let router = if let Some(cors) = ctx
        .config
        .server
        .middlewares
        .cors
        .as_ref()
        .filter(|cors| cors.enable)
    {
        router.layer(cors.cors()?)
    } else {
        router
    };
    let writes_on_read = ctx
        .shared_store
        .get::<WritesOnRead>()
        .ok_or_else(|| loco_rs::Error::Message("write-on-read paths missing".into()))?;
    let router = router.layer(axum::middleware::from_fn_with_state(
        (ctx.clone(), writes_on_read.clone()),
        controllers::middleware::maintenance::maintenance_guard,
    ));
    let settings = ctx.config.settings::<crate::data::settings::Settings>()?;
    let router = if settings.http_allowed_networks.is_empty() {
        router
    } else {
        router.layer(axum::middleware::from_fn_with_state(
            std::sync::Arc::<[ipnet::IpNet]>::from(settings.http_allowed_networks),
            controllers::middleware::client_network::require_allowed_network,
        ))
    };
    let router = router.layer(axum::middleware::from_fn_with_state(
        ctx.clone(),
        controllers::middleware::signed_payload::verify_signed_payload,
    ));
    let router = controllers::middleware::access_log::layer(router, ctx, writes_on_read);
    let router = router.layer(axum::middleware::from_fn_with_state(
        std::sync::Arc::<[ipnet::IpNet]>::from(settings.trusted_proxies),
        controllers::middleware::client_network::resolve_client_ip,
    ));
    // Loco applies `remote_ip` inside the routes, so its source is not yet set when `resolve_client_ip` runs.
    // The same extension, added outside it, makes `YORISHIRO_CLIENT_IP_SOURCE` take effect.
    Ok(match ctx.config.server.middlewares.remote_ip.as_ref() {
        Some(remote_ip) if remote_ip.enable => {
            router.layer(remote_ip.source.clone().into_extension())
        }
        _ => router,
    })
}

pub(crate) fn register_base_tasks(tasks: &mut Tasks) {
    use tasks::Audited;
    tasks.register(
        Audited::operator(tasks::inspect_tenant_retirement::InspectTenantRetirement).reading(),
    );
    tasks.register(Audited::operator(tasks::inspect_legacy_keys::InspectLegacyKeys).reading());
    tasks.register(Audited::operator(tasks::disable_tenant::DisableTenant));
    tasks.register(Audited::operator(tasks::delete_tenant::DeleteTenant));
    tasks.register(Audited::service(
        tasks::delete_due_tenants::DeleteDueTenants,
    ));
    tasks.register(Audited::service(
        tasks::purge_audit_events::PurgeAuditEvents,
    ));
    tasks.register(Audited::service(
        tasks::purge_query_embeddings::PurgeQueryEmbeddings,
    ));
    tasks.register(Audited::service(
        tasks::purge_expired_sessions::PurgeExpiredSessions,
    ));
    tasks.register(Audited::service(
        tasks::purge_oauth_clients::PurgeOauthClients,
    ));
    tasks.register(Audited::service(
        tasks::purge_queue_lifecycles::PurgeQueueLifecycles,
    ));
    tasks.register(Audited::operator(tasks::read_audit_events::ReadAuditEvents).reading());
    tasks.register(Audited::operator(
        tasks::reset_root_password::ResetRootPassword,
    ));
    // tasks-inject
    tasks.register(Audited::operator(tasks::delete_user::DeleteUser));
    tasks.register(Audited::operator(
        tasks::resync_embeddings::ResyncEmbeddings,
    ));
    tasks.register(Audited::service(
        tasks::embedding_index_maintenance::EmbeddingIndexMaintenance,
    ));
    tasks.register(Audited::operator(tasks::maintenance::Maintenance));
    tasks.register(Audited::operator(tasks::maintenance_status::MaintenanceStatus).reading());
    tasks.register(Audited::operator(tasks::cutover_drain_status::CutoverDrainStatus).reading());
    tasks.register(Audited::operator(tasks::cutover_entities::CutoverEntities).reading());
    tasks.register(Audited::operator(tasks::inspect_queue_job::InspectQueueJob).reading());
    tasks.register(Audited::service(
        tasks::recover_worker_dispatches::RecoverWorkerDispatches,
    ));
    tasks.register(Audited::service(tasks::reindex_scheduler::ReindexScheduler));
    tasks.register(tasks::db_load_guard::DbLoadGuard);
}

/// The embedding provider is deliberately not among them: it can hold a model of a gigabyte or more, and the API and MCP server, the scheduler, and every CLI command run without one.
/// Only a process that consumes the queue installs it, in [`connect_workers`].
fn install_services(ctx: AppContext) -> Result<AppContext> {
    let settings = ctx.config.settings::<crate::data::settings::Settings>()?;
    initializers::auth::install(&ctx);
    initializers::embedding::install(&ctx, &settings);
    initializers::rate_limit::install(&ctx, &settings);
    ctx.shared_store.insert(settings.timezone);
    Ok(ctx)
}
