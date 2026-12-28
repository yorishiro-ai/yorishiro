//! Loads `config/<environment>.yaml` and rejects settings the application cannot run with.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use loco_rs::{
    Error, Result,
    config::{Config, QueueConfig, WorkerMode},
    environment::Environment,
};
use sea_orm::sqlx::sqlite::SqliteConnectOptions;

use crate::error::YorishiroError;
use crate::models::entity_embeddings::MAX_EMBEDDING_DIMENSIONS;

/// Production is the embedded defaults, with environment overrides and then `production.yaml` merged over them.
pub fn load(environment: &Environment) -> Result<Config> {
    let folder = crate::data::env::config_folder().map(PathBuf::from);
    let path = folder.as_deref().unwrap_or_else(|| Path::new("config"));
    let production = matches!(environment, Environment::Production);
    if production && path.join("production.local.yaml").try_exists()? {
        return Err(Error::Message(
            "production.local.yaml is not supported; move its settings to production.yaml or environment variables".into(),
        ));
    }
    let config = if production {
        load_production(environment, path)?
    } else if let Some(folder) = folder.as_deref() {
        // `Environment::load` reads the variable as UTF-8 and would fall back to `./config` for any other path.
        environment.load_from_folder(folder)?
    } else {
        environment.load()?
    };
    validate(&config)?;
    Ok(config)
}

/// `production.yaml` states only what differs from the defaults, so it is staged as the local file Loco merges over them.
fn load_production(environment: &Environment, folder: &Path) -> Result<Config> {
    let mut builder = tempfile::Builder::new();
    // The administrator's file holds secrets.
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let staging = builder.tempdir()?;
    fs::write(
        staging.path().join("production.yaml"),
        include_str!("../../config/production.yaml"),
    )?;
    let written = folder.join("production.yaml");
    let staged = staging.path().join("production.local.yaml");
    if written.try_exists()? {
        fs::copy(&written, &staged)?;
    }
    Config::from_folder(environment, staging.path()).map_err(|error| {
        // Name the administrator's file, not its staged copy.
        Error::Message(format!("{error:?}").replace(
            &staged.display().to_string(),
            &written.display().to_string(),
        ))
    })
}

pub fn validate(config: &Config) -> Result<()> {
    validate_queue_policy(config)?;
    validate_http_config(config)?;
    validate_settings(config)
}

fn validate_http_config(config: &Config) -> Result<()> {
    if let Some(cors) = config
        .server
        .middlewares
        .cors
        .as_ref()
        .filter(|cors| cors.enable)
    {
        for origin in &cors.allow_origins {
            let valid = origin.parse::<axum::http::Uri>().is_ok_and(|uri| {
                matches!(uri.scheme_str(), Some("http" | "https"))
                    && uri
                        .authority()
                        .is_some_and(|authority| !authority.as_str().contains(['*', '@']))
                    && uri.path() == "/"
                    && uri.query().is_none()
                    && !origin.ends_with('/')
            });
            if !valid {
                return Err(Error::Message(
                    "server.middlewares.cors.allow_origins requires exact http(s) origins without wildcards or paths".into(),
                ));
            }
        }
        let _ = cors.cors()?;
    }
    Ok(())
}

fn validate_settings(config: &Config) -> Result<()> {
    let settings = config.settings::<crate::data::settings::Settings>()?;
    crate::workers::target::targets_for_start(&settings.worker_targets)
        .map_err(|error| Error::Message(format!("settings.worker_targets: {error}")))?;
    let t = &settings.http_timeouts;
    if [
        t.embedding_request_seconds,
        t.local_embedding_seconds,
        t.model_fetch_connect_seconds,
        t.model_fetch_read_seconds,
        t.oauth_discovery_seconds,
        t.provider_check_seconds,
    ]
    .contains(&0)
    {
        return Err(Error::Message(
            "settings.http_timeouts values must be greater than zero".into(),
        ));
    }
    if settings.trusted_proxies.is_empty()
        && config
            .server
            .middlewares
            .remote_ip
            .as_ref()
            .is_some_and(|remote_ip| {
                remote_ip.enable
                    && remote_ip.source
                        != loco_rs::controller::middleware::remote_ip::ClientIpSource::ConnectInfo
            })
    {
        return Err(Error::Message(
            "settings.trusted_proxies must list the proxies when server.middlewares.remote_ip.source is not ConnectInfo".into(),
        ));
    }
    if settings.max_tenants < 0 {
        return Err(Error::Message(
            "settings.max_tenants must not be negative".into(),
        ));
    }
    if settings
        .mcp
        .allowed_hosts
        .iter()
        .any(|host| host.trim() == "*")
    {
        return Err(Error::Message(
            "settings.mcp.allowed_hosts must not contain wildcard hosts".into(),
        ));
    }
    validate_embedding(config, &settings.embedding)?;
    if settings.embedding.local_max_sequence_length == 0
        || settings.rate_limit.auth_max_requests == 0
        || settings.rate_limit.auth_window_seconds == 0
        || settings.rate_limit.search_tokens_per_minute == 0
        || settings.db_load_guard.sustain_seconds == 0
        || settings.db_load_guard.poll_seconds == 0
        || settings.embedding.provider_concurrency == 0
    {
        return Err(Error::Message(
            "embedding provider concurrency, sequence length, rate limits, and database load guard durations must be greater than zero".into(),
        ));
    }
    let processes = settings.processes;
    if [processes.server, processes.worker, processes.jobs]
        .iter()
        .any(|process| process.num_workers == Some(0) || process.max_connections == Some(0))
    {
        return Err(Error::Message(
            "settings.processes num_workers and max_connections must be greater than zero".into(),
        ));
    }
    settings.limits.audit_cutoff()?;
    let dispatch = settings.dispatch;
    if dispatch.poll_interval().is_zero()
        || dispatch.enqueue_timeout().is_zero()
        || dispatch.publish_concurrency == 0
    {
        return Err(Error::Message(
            "settings.dispatch poll_interval_ms, enqueue_timeout_ms and publish_concurrency must be greater than zero"
                .into(),
        ));
    }
    if dispatch.orphaned_grace_seconds == 0 || dispatch.orphaned_batch == 0 {
        return Err(Error::Message(
            "settings.dispatch.orphaned_grace_seconds and orphaned_batch must be greater than zero"
                .into(),
        ));
    }
    if Duration::from_secs(dispatch.claim_lease_seconds.into()) <= dispatch.enqueue_timeout() {
        return Err(Error::Message(
            "settings.dispatch.claim_lease_seconds must exceed enqueue_timeout_ms".into(),
        ));
    }
    Ok(())
}

fn validate_embedding(config: &Config, embedding: &crate::data::settings::Embedding) -> Result<()> {
    if !(1..=MAX_EMBEDDING_DIMENSIONS).contains(&embedding.dimensions) {
        return Err(Error::Message(format!(
            "settings.embedding.dimensions must be between 1 and {MAX_EMBEDDING_DIMENSIONS}"
        )));
    }
    if !(1..=120_000).contains(&embedding.query_timeout_ms) {
        return Err(Error::Message(
            "settings.embedding.query_timeout_ms must be between 1 and 120000".into(),
        ));
    }
    if config
        .server
        .middlewares
        .timeout_request
        .as_ref()
        .is_some_and(|timeout| timeout.enable && timeout.timeout <= embedding.query_timeout_ms)
    {
        return Err(Error::Message(
            "server.middlewares.timeout_request.timeout must exceed settings.embedding.query_timeout_ms".into(),
        ));
    }
    Ok(())
}

/// The configured worker count of the selected queue provider.
///
/// The SQL and Redis-compatible providers all carry `num_workers`; a provider added later must decide its own value here rather than at each call site.
#[must_use]
pub const fn queue_workers(queue: &QueueConfig) -> Option<u32> {
    match queue {
        QueueConfig::Postgres(queue) => Some(queue.num_workers),
        QueueConfig::Redis(queue) => Some(queue.num_workers),
        QueueConfig::Sqlite(queue) => Some(queue.num_workers),
        _ => None,
    }
}

pub fn validate_queue_policy(config: &Config) -> Result<()> {
    if config.workers.mode != WorkerMode::BackgroundQueue {
        return Err(Error::Message(
            "the configured worker mode is not supported; use the built-in queue mode".into(),
        ));
    }
    let Some(queue) = config.queue.as_ref() else {
        return Err(Error::Message(
            "BackgroundQueue requires a configured queue provider".into(),
        ));
    };
    // Restrict the existing SQL providers only; future providers validate their own backend requirements.
    let sqlite_database = is_sqlite_uri(&config.database.uri);
    let mismatch = match queue {
        QueueConfig::Postgres(_) if sqlite_database => {
            Some("a PostgreSQL queue is not allowed with a SQLite database")
        }
        QueueConfig::Sqlite(_) if !sqlite_database => {
            Some("a SQLite queue is not allowed with a PostgreSQL database")
        }
        _ => None,
    };
    if let Some(message) = mismatch {
        return Err(YorishiroError::invalid_input(
            message,
            "Use a SQL queue matching the database, or a Redis-compatible queue",
        )
        .into());
    }
    let workers = queue_workers(queue)
        .ok_or_else(|| Error::Message("queue provider is not supported by this build".into()))?;
    let uri = match queue {
        QueueConfig::Postgres(queue) => Some(&queue.uri),
        QueueConfig::Redis(queue) => Some(&queue.uri),
        QueueConfig::Sqlite(queue) => Some(&queue.uri),
        _ => None,
    };
    if uri.is_some_and(String::is_empty) {
        return Err(Error::Message(
            "the queue has no URL; set QUEUE_URL or queue.uri".into(),
        ));
    }
    if workers == 0 {
        return Err(Error::Message(
            "queue.num_workers must be greater than zero for deterministic scheduling".into(),
        ));
    }
    reject_shared_sqlite_file(config, queue)?;
    Ok(())
}

/// The most connections a SQLite database pool is expected to need.
///
/// SQLite admits one writer at a time, so connections beyond a small pool only queue behind its write lock and surface as `SQLITE_BUSY` waits.
pub const SQLITE_POOL_ADVISORY_LIMIT: u32 = 16;

/// Valid settings that cannot add throughput on the configured database and queue pair.
///
/// A SQLite queue dequeues under `BEGIN IMMEDIATE`, so its workers serialize on one write lock, and a SQLite database has the same single writer.
/// PostgreSQL claims queue rows with `FOR UPDATE SKIP LOCKED` and Redis-compatible queues need no database lock, so they are the topologies where `num_workers` scales.
/// PostgreSQL with a Redis-compatible queue additionally keeps queue polling off the database.
#[must_use]
pub fn topology_advisories(config: &Config) -> Vec<String> {
    let mut advisories = Vec::new();
    if let Some(QueueConfig::Sqlite(queue)) = config.queue.as_ref()
        && queue.num_workers > 1
    {
        advisories.push(format!(
            "queue.num_workers is {} on a SQLite queue, whose dequeue serializes behind one write lock: extra workers add contention, not throughput; use 1, or a Redis-compatible queue (a PostgreSQL queue is supported only with a PostgreSQL database)",
            queue.num_workers
        ));
    }
    if is_sqlite_uri(&config.database.uri)
        && config.database.max_connections > SQLITE_POOL_ADVISORY_LIMIT
    {
        advisories.push(format!(
            "database.max_connections is {} on SQLite, which has a single writer: connections beyond {SQLITE_POOL_ADVISORY_LIMIT} only wait on its write lock",
            config.database.max_connections
        ));
    }
    let sqlite_database = is_sqlite_uri(&config.database.uri);
    if sqlite_database && matches!(config.queue.as_ref(), Some(QueueConfig::Redis(_))) {
        advisories.push(
            "SQLite with a Redis-compatible queue is supported, but keep every worker on the database's host: remote workers cannot open its SQLite file, and SQLite's named locks are no-ops".into(),
        );
    }
    advisories
}

/// Redis workers poll only the queues the configuration names, so a job sent to any other would sit there with nothing ever dequeuing it.
/// The SQL providers ignore queue names and are left alone.
pub fn serve_worker_queues(config: &mut Config, queues: &[String]) {
    let Some(QueueConfig::Redis(redis)) = config.queue.as_mut() else {
        return;
    };
    let served = redis.queues.get_or_insert_with(Vec::new);
    for queue in queues {
        if !served.contains(queue) {
            served.push(queue.clone());
        }
    }
}

fn reject_shared_sqlite_file(config: &Config, queue: &QueueConfig) -> Result<()> {
    let QueueConfig::Sqlite(queue) = queue else {
        return Ok(());
    };
    if !is_sqlite_uri(&config.database.uri) {
        return Ok(());
    }

    let Some(database_file) = sqlite_file_identity(&config.database.uri)? else {
        return Ok(());
    };
    let Some(queue_file) = sqlite_file_identity(&queue.uri)? else {
        return Ok(());
    };
    if database_file == queue_file || same_existing_file(&database_file, &queue_file) {
        return Err(Error::Message(format!(
            "SQLite database and queue resolve to the same file ({}); set QUEUE_URL or queue.uri to a separate SQLite file such as sqlite://yorishiro_queue.sqlite3?mode=rwc",
            database_file.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn same_existing_file(first: &Path, second: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;

    match (fs::metadata(first), fs::metadata(second)) {
        (Ok(first), Ok(second)) => first.dev() == second.dev() && first.ino() == second.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_existing_file(_first: &Path, _second: &Path) -> bool {
    false
}

fn is_sqlite_uri(uri: &str) -> bool {
    uri.starts_with("sqlite:")
}

fn sqlite_file_identity(uri: &str) -> Result<Option<PathBuf>> {
    let options = SqliteConnectOptions::from_str(uri)
        .map_err(|err| Error::Message(format!("invalid SQLite URI {uri:?}: {err}")))?;
    let filename = options.get_filename();
    if filename.as_os_str().is_empty()
        || filename
            .to_string_lossy()
            .starts_with("file:sqlx-in-memory-")
    {
        return Ok(None);
    }

    let path = if filename.is_absolute() {
        filename.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| Error::Message(format!("failed to resolve SQLite URI path: {err}")))?
            .join(filename)
    };
    Ok(Some(normalize_sqlite_path(&path)))
}

fn normalize_sqlite_path(path: &Path) -> PathBuf {
    let mut unresolved = path.to_path_buf();
    let mut suffix = Vec::new();
    while !unresolved.exists() {
        if let Some(name) = unresolved.file_name() {
            suffix.push(name.to_owned());
        }
        if !unresolved.pop() {
            break;
        }
    }
    let base = fs::canonicalize(&unresolved).unwrap_or(unresolved);
    let mut normalized = lexical_normalize(&base);
    for component in suffix.iter().rev() {
        normalized.push(component);
    }
    lexical_normalize(&normalized)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}
