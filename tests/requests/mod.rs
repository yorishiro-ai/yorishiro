pub(crate) mod jobs;
pub(crate) mod postgres;
mod sqlite;
#[cfg(feature = "enterprise")]
pub(crate) use sqlite::close_app_pools_sqlite;
use sqlite::{boot_sqlite, remove_sqlite_files, sqlite_queue_path};
pub(crate) mod fixtures;

#[cfg(feature = "enterprise")]
fn licence_active(ctx: &loco_rs::app::AppContext) -> bool {
    use yorishiro::edition::ee::controllers::middleware::edition::LicenceState;
    ctx.shared_store
        .get::<std::sync::Arc<LicenceState>>()
        .is_some_and(|state| state.is_active())
}

/// Makes the booted app licensed for a test that needs more than the unlicensed one-tenant deployment cap.
#[cfg(feature = "enterprise")]
pub(crate) fn require_licence(ctx: &loco_rs::app::AppContext) {
    if licence_active(ctx) {
        return;
    }
    assert!(
        std::env::var("YORISHIRO_LICENSE_KEY")
            .unwrap_or_default()
            .is_empty(),
        "YORISHIRO_LICENSE_KEY is set but the licence is not valid at boot"
    );
    fixtures::install_licence(ctx, "pro");
}

/// Whether the booted app's queue provider is Redis (Valkey).
pub(crate) fn uses_redis_queue(ctx: &loco_rs::app::AppContext) -> bool {
    matches!(
        ctx.config.queue,
        Some(loco_rs::config::QueueConfig::Redis(_))
    )
}

/// Whether the booted app's queue provider is SQLite.
pub(crate) fn uses_sqlite_queue(ctx: &loco_rs::app::AppContext) -> bool {
    matches!(
        ctx.config.queue,
        Some(loco_rs::config::QueueConfig::Sqlite(_))
    )
}

/// One configuration change for a booted app: a dotted path into `Config` such as `settings.max_tenants`, and its value.
pub(crate) type Override = (&'static str, serde_json::Value);

/// Caps the tenants a booted app accepts.
pub(crate) fn max_tenants(limit: i32) -> Override {
    ("settings.max_tenants", limit.into())
}

/// Boots a licensed deployment that can create more than one tenant.
#[cfg(feature = "enterprise")]
#[expect(
    clippy::future_not_send,
    reason = "matches the request harness callback"
)]
pub(crate) async fn boot_multitenant_request<F, Fut>(callback: F)
where
    F: FnOnce(TestServer, loco_rs::app::AppContext) -> Fut,
    Fut: Future<Output = ()>,
{
    boot_request_with::<yorishiro::App, _, _>(&[max_tenants(0)], move |request, ctx| {
        require_licence(&ctx);
        callback(request, ctx)
    })
    .await;
}

/// Boots the app without a licence key, whatever the ambient environment holds.
pub(crate) fn unlicensed() -> Override {
    ("initializers.licence_key", "".into())
}

/// Applies the overrides to a freshly loaded configuration; the process environment is never touched.
fn apply_config_overrides(config: Config, overrides: &[Override]) -> Config {
    let mut document = serde_json::to_value(config).expect("serialise config");
    for (path, value) in overrides {
        let mut node = &mut document;
        for key in path.split('.') {
            node = node
                .as_object_mut()
                .expect("config path crosses a non-object")
                .entry(key)
                .or_insert(serde_json::Value::Null);
            if node.is_null() {
                *node = serde_json::json!({});
            }
        }
        *node = value.clone();
    }
    let config = serde_json::from_value(document).expect("overridden config stays valid");
    yorishiro::data::config::validate(&config).expect("overridden config passes validation");
    config
}

use futures::FutureExt;
use loco_rs::TestServer;
use loco_rs::app::Hooks;
use loco_rs::{config::Config, environment::Environment};
use std::net::SocketAddr;

fn request_config(overrides: &[Override]) -> Config {
    // Load the shipped file without picking up a local deployment's connection settings.
    let folder = tempfile::tempdir().expect("create request test config directory");
    std::fs::write(
        folder.path().join("production.yaml"),
        include_str!("../../config/production.yaml"),
    )
    .expect("write shipped production config");
    let config = Config::from_folder(&Environment::Production, folder.path())
        .expect("load production config for request test");
    // Keep the docs available to request tests and avoid downloading a model by default.
    let overrides: Vec<Override> = [
        (
            "YORISHIRO_DOCS_ENABLED",
            ("settings.docs_enabled", true.into()),
        ),
        (
            "YORISHIRO_EMBEDDING_PROVIDER",
            ("settings.embedding.provider", "none".into()),
        ),
        // A fixed master key so request tests can exercise stored credential secrets.
        (
            "YORISHIRO_CREDENTIAL_SECRET_KEY",
            (
                "settings.credentials.secret_key",
                "eW9yaXNoaXJvLXRlc3QtY3JlZGVudGlhbC1rZXktMzI=".into(),
            ),
        ),
    ]
    .into_iter()
    .filter_map(|(env, setting)| std::env::var_os(env).is_none().then_some(setting))
    // Dozens of tests create databases and migrate them at once; waiting longer for a connection than the production default keeps a loaded machine from failing a boot.
    .chain([
        ("database.connect_timeout", 30_000.into()),
        // The provider stubs listen on the loopback interface.
        (
            "settings.provider_allowed_networks",
            serde_json::json!(["127.0.0.0/8"]),
        ),
    ])
    .chain(overrides.iter().cloned())
    .collect();
    apply_config_overrides(config, &overrides)
}

/// Close every connection pool this app opens on a PostgreSQL test database.
pub(crate) async fn close_app_pools(ctx: &loco_rs::app::AppContext) {
    yorishiro::App::on_shutdown(ctx).await;
    if let Some(queue) = &ctx.queue_provider {
        queue.close().await.expect("close test queue");
    }
    if let Some(db) = ctx.shared_store.get::<yorishiro::db::DbHandle>() {
        db.identity.close().await;
        db.tenant.pool().close().await;
    }
    ctx.db.clone().close().await.expect("close test database");
    if let Some(path) = sqlite_queue_path(&ctx.config) {
        remove_sqlite_files(&path);
    }
}

/// Whether `DATABASE_URL` names a SQLite backend (file or in-memory).
fn is_sqlite_backend() -> bool {
    let url = std::env::var("DATABASE_URL").unwrap_or_default();
    url.starts_with("sqlite:")
}

/// Entry point for request tests on either backend.
/// SQLite boots on its own database file per test.
/// PostgreSQL gets a throwaway database created from `template1` per test, so tests never share tenants or state.
/// Its future is boxed: nested boots (two contexts in one test) would otherwise keep every callback state machine on the test thread's small stack.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn boot_request<H: Hooks, F, Fut>(callback: F)
where
    F: FnOnce(TestServer, loco_rs::app::AppContext) -> Fut,
    Fut: Future<Output = ()>,
{
    boot_request_with::<H, _, _>(&[], callback).await;
}

/// `boot_request` with the configuration changed by `overrides`.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn boot_request_with<H: Hooks, F, Fut>(overrides: &[Override], callback: F)
where
    F: FnOnce(TestServer, loco_rs::app::AppContext) -> Fut,
    Fut: Future<Output = ()>,
{
    let _environment = crate::EnvironmentRead::enter();
    let mut config = request_config(overrides);
    if is_sqlite_backend() {
        boot_sqlite::<H, _, _>(config, callback).await;
        return;
    }
    let database_uri = postgres::create(&config.database.uri).await;
    if let Some(loco_rs::config::QueueConfig::Postgres(queue)) = config.queue.as_mut()
        && queue.uri == config.database.uri
    {
        queue.uri.clone_from(&database_uri);
    }
    config.database.uri.clone_from(&database_uri);
    let outcome = std::panic::AssertUnwindSafe(async {
        let (request, ctx) = serve::<H>(config).await;
        let result = std::panic::AssertUnwindSafe(Box::pin(callback(request, ctx.clone())))
            .catch_unwind()
            .await;
        close_app_pools(&ctx).await;
        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    })
    .catch_unwind()
    .await;
    postgres::drop(&database_uri).await;
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// Boots an isolated request app with its configured timezone overridden.
#[expect(
    clippy::future_not_send,
    reason = "test harness supports thread-local HTTP futures, environment guards, and callbacks"
)]
pub(crate) async fn boot_request_with_timezone<H: Hooks, F, Fut>(
    timezone: &'static str,
    callback: F,
) where
    F: FnOnce(TestServer, loco_rs::app::AppContext) -> Fut,
    Fut: Future<Output = ()>,
{
    boot_request_with::<H, _, _>(&[("settings.timezone", timezone.into())], callback).await;
}

/// Boots the app with a free port and wraps its router in a `TestServer`, as loco's own `request_internal` does.
async fn serve<H: Hooks>(mut config: Config) -> (TestServer, loco_rs::app::AppContext) {
    static NEXT_DATABASE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    if let Some(loco_rs::config::QueueConfig::Redis(queue)) = config.queue.as_mut() {
        let database = NEXT_DATABASE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        assert!(database < 65536, "matrix Redis logical databases exhausted");
        let uri = queue.uri.trim_end_matches('/');
        let base = match uri.rsplit_once('/') {
            Some((head, db)) if !db.is_empty() && db.bytes().all(|b| b.is_ascii_digit()) => head,
            _ => uri,
        };
        queue.uri = format!("{base}/{database}");
        // A logical database outlives the run that filled it.
        queue.dangerously_flush = true;
    }
    config.server.port = loco_rs::testing::prelude::get_available_port().await;
    let boot = H::boot(
        loco_rs::boot::StartMode::ServerOnly,
        &Environment::Test,
        config,
    )
    .await
    .expect("boot app");
    let routes = boot
        .router
        .clone()
        .expect("app must have routes after boot");
    let server = TestServer::new(routes.into_make_service_with_connect_info::<SocketAddr>())
        .expect("build TestServer");
    (server, boot.app_context)
}
