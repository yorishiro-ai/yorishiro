use loco_rs::config::QueueConfig;
use loco_rs::environment::Environment;
use serial_test::serial;

use yorishiro::data::config::load;

use super::EnvGuard;

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn deployment_worker_targets_default_to_shared_and_require_valid_tags() {
    let guard = EnvGuard::capture(&["DATABASE_URL", "QUEUE_URL", "YORISHIRO_WORKER_TARGETS"]);
    guard.set(
        "DATABASE_URL",
        "sqlite:///tmp/worker-target-config.sqlite3?mode=rwc",
    );
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/worker-target-queue.sqlite3?mode=rwc",
    );
    guard.remove("YORISHIRO_WORKER_TARGETS");
    let config = load(&Environment::Development).unwrap();
    let settings = config
        .settings::<yorishiro::data::settings::Settings>()
        .unwrap();
    assert_eq!(settings.worker_targets, vec!["worker-target:shared"]);
    guard.set(
        "YORISHIRO_WORKER_TARGETS",
        r#"["worker-target:shared","worker-target:official"]"#,
    );
    assert!(load(&Environment::Development).is_ok());
    for value in [
        "[]",
        r#"["official"]"#,
        r#"["worker-target:tenant:not-a-uuid"]"#,
    ] {
        guard.set("YORISHIRO_WORKER_TARGETS", value);
        let error = load(&Environment::Development).expect_err("invalid target declaration");
        assert!(
            error.to_string().contains("settings.worker_targets"),
            "{error}"
        );
    }
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn development_uses_loco_environment_config_and_typed_settings() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("DATABASE_URL", "sqlite:///tmp/config-load.sqlite3?mode=rwc");
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/config-load-queue.sqlite3?mode=rwc",
    );
    guard.remove("YORISHIRO_QUEUE_KIND");
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");

    let config = load(&Environment::Development).unwrap();
    let settings = config.settings::<serde_json::Value>().unwrap();

    assert_eq!(
        config.database.uri,
        "sqlite:///tmp/config-load.sqlite3?mode=rwc"
    );
    assert_eq!(settings["embedding"]["provider"], "none");
}

/// All environments select the SQL backend and queue provider the same way.
#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn environments_follow_the_database_and_queue_kind() {
    let guard = EnvGuard::capture(&["DATABASE_URL", "QUEUE_URL", "YORISHIRO_QUEUE_KIND", "PORT"]);
    guard.set("PORT", "5151");
    for (database, kind, queue) in [
        (
            "postgres://user:o'brien@db/app",
            None,
            "postgres://user:o'brien@queue/app",
        ),
        (
            "sqlite://owner's-db.sqlite3?mode=rwc",
            None,
            "sqlite://owner's-queue.sqlite3?mode=rwc",
        ),
        ("sqlite://db.sqlite3?mode=rwc", None, "sqlite::memory:"),
        ("postgres://db/app", Some("Redis"), "redis://redis:6379/15"),
        ("postgresql://db/app", None, "postgresql://db/queue"),
        ("postgres://db/app", Some("Postgres"), "postgres://db/queue"),
        (
            "sqlite://db.sqlite3?mode=rwc",
            Some("Sqlite"),
            "sqlite::memory:",
        ),
        (
            "sqlite://db.sqlite3?mode=rwc",
            Some("Redis"),
            "rediss://:o'brien@redis:6379/15",
        ),
    ] {
        match kind {
            Some(kind) => guard.set("YORISHIRO_QUEUE_KIND", kind),
            None => guard.remove("YORISHIRO_QUEUE_KIND"),
        }
        guard.set("DATABASE_URL", database);
        guard.set("QUEUE_URL", queue);
        for environment in [
            Environment::Production,
            Environment::Development,
            Environment::Test,
        ] {
            let config = load(&environment).unwrap();
            assert_eq!(config.database.uri, database);
            assert_eq!(config.server.port, 5151);
            match config.queue.unwrap() {
                QueueConfig::Postgres(actual) => {
                    assert!(database.starts_with("postgres") && kind != Some("Redis"));
                    assert_eq!(actual.uri, queue);
                }
                QueueConfig::Sqlite(actual) => {
                    assert!(database.starts_with("sqlite") && kind != Some("Redis"));
                    assert_eq!(actual.uri, queue);
                }
                QueueConfig::Redis(actual) => {
                    assert!(kind.is_some());
                    assert_eq!(actual.uri, queue);
                }
                other => panic!("unexpected queue provider: {other:?}"),
            }
        }
    }
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active across all template loads"
)]
async fn shipped_configs_reject_queue_typos_and_preserve_quoted_strings() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_API_KEY",
        "YORISHIRO_OAUTH_CLIENT_SECRET",
    ]);
    guard.set("DATABASE_URL", "postgres://db/app");
    guard.remove("QUEUE_URL");
    let quoted = "o'brien: \"test\" # value";
    guard.set("YORISHIRO_EMBEDDING_API_KEY", quoted);
    guard.set("YORISHIRO_OAUTH_CLIENT_SECRET", quoted);
    for environment in [
        Environment::Development,
        Environment::Test,
        Environment::Production,
    ] {
        for invalid in ["Rdeis", ""] {
            guard.set("YORISHIRO_QUEUE_KIND", invalid);
            let error = load(&environment).unwrap_err().to_string();
            assert!(error.contains("YORISHIRO_QUEUE_KIND"), "{error}");
        }
        guard.remove("YORISHIRO_QUEUE_KIND");
        let config = load(&environment).unwrap();
        assert_eq!(
            config.settings::<serde_json::Value>().unwrap()["embedding"]["api_key"],
            quoted
        );
        assert_eq!(
            config.initializers.unwrap()["oauth"]["client_secret"],
            quoted
        );
    }
}

/// With no queue URL set, the queue shares the database URL.
#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn a_postgres_test_queue_defaults_to_the_database() {
    let guard = EnvGuard::capture(&["DATABASE_URL", "QUEUE_URL", "YORISHIRO_QUEUE_KIND"]);
    guard.remove("YORISHIRO_QUEUE_KIND");
    guard.remove("QUEUE_URL");
    guard.set("DATABASE_URL", "postgres://db/app");
    let config = load(&Environment::Test).unwrap();
    assert!(matches!(
        config.queue,
        Some(QueueConfig::Postgres(ref queue)) if queue.uri == "postgres://db/app"
    ));
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn test_configs_disable_external_embedding_downloads_by_default() {
    let guard = EnvGuard::capture(&["DATABASE_URL", "QUEUE_URL", "YORISHIRO_EMBEDDING_PROVIDER"]);
    guard.set("DATABASE_URL", "sqlite:///tmp/test.sqlite3?mode=rwc");
    guard.set("QUEUE_URL", "sqlite:///tmp/test-queue.sqlite3?mode=rwc");
    guard.remove("YORISHIRO_EMBEDDING_PROVIDER");

    let config = load(&Environment::Test).unwrap();
    let settings = config.settings::<serde_json::Value>().unwrap();

    assert_eq!(settings["embedding"]["provider"], "none");
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn production_config_is_the_packaged_loco_config() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.remove("DATABASE_URL");
    guard.remove("QUEUE_URL");
    guard.remove("YORISHIRO_QUEUE_KIND");
    guard.remove("YORISHIRO_EMBEDDING_PROVIDER");

    let config = load(&Environment::Production).unwrap();
    let settings = config.settings::<serde_json::Value>().unwrap();

    assert_eq!(
        config.database.uri,
        "sqlite:///var/lib/yorishiro/yorishiro.sqlite3?mode=rwc"
    );
    assert_eq!(settings["embedding"]["provider"], "local");
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn production_uses_embedded_defaults_and_ignores_the_example() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("production.yaml.example"),
        "invalid: [",
    )
    .unwrap();

    let guard = EnvGuard::capture(&[
        "LOCO_CONFIG_FOLDER",
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("LOCO_CONFIG_FOLDER", directory.path().to_str().unwrap());
    guard.set(
        "DATABASE_URL",
        "sqlite:///tmp/packaged-fallback.sqlite3?mode=rwc",
    );
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/packaged-fallback-queue.sqlite3?mode=rwc",
    );
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");

    let config = load(&Environment::Production).unwrap();
    let file_config = loco_rs::config::Config::from_folder(
        &Environment::Production,
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/config")),
    )
    .unwrap();
    assert!(
        serde_json::to_value(&config).unwrap() == serde_json::to_value(&file_config).unwrap(),
        "embedded and file-based production settings differ"
    );
    assert_eq!(
        config.database.uri,
        "sqlite:///tmp/packaged-fallback.sqlite3?mode=rwc"
    );
    assert!(!directory.path().join("production.yaml").exists());
    std::fs::remove_file(directory.path().join("production.yaml.example")).unwrap();
    let config_without_example = load(&Environment::Production).unwrap();
    assert_eq!(config_without_example.database.uri, config.database.uri);

    std::fs::write(directory.path().join("production.local.yaml"), "{}").unwrap();
    for base_exists in [false, true] {
        if base_exists {
            std::fs::copy(
                "config/production.yaml",
                directory.path().join("production.yaml"),
            )
            .unwrap();
        }
        let error = load(&Environment::Production).unwrap_err().to_string();
        assert!(
            error.contains("move its settings to production.yaml or environment variables"),
            "{error}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn config_folder_preserves_non_utf8_paths() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join(OsStr::from_bytes(b"config-\xff"));
    std::fs::create_dir(&folder).unwrap();
    let production = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/config/production.yaml"
    ))
    .unwrap();
    let default = r#"get_env(name="YORISHIRO_MAX_TENANTS", default="1")"#;
    assert!(production.contains(default));
    std::fs::write(
        folder.join("production.yaml"),
        production.replace(
            default,
            r#"get_env(name="YORISHIRO_MAX_TENANTS", default="7")"#,
        ),
    )
    .unwrap();

    let guard = EnvGuard::capture(&[
        "LOCO_CONFIG_FOLDER",
        "YORISHIRO_MAX_TENANTS",
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("LOCO_CONFIG_FOLDER", &folder);
    guard.set("DATABASE_URL", "sqlite::memory:");
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/non-utf8-config-queue.sqlite3?mode=rwc",
    );
    guard.set("YORISHIRO_QUEUE_KIND", "Sqlite");
    guard.remove("YORISHIRO_MAX_TENANTS");
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");

    let config = load(&Environment::Production).unwrap();
    assert_eq!(config.database.uri, "sqlite::memory:");
    assert_eq!(
        config.settings.as_ref().unwrap()["max_tenants"],
        7,
        "the non-UTF-8 folder was not read"
    );
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn production_selects_queue_provider_independently_from_database() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("DATABASE_URL", "postgres://db/yorishiro");
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");
    guard.remove("YORISHIRO_QUEUE_KIND");
    guard.remove("QUEUE_URL");

    let postgres_queue = load(&Environment::Production).unwrap();

    assert_eq!(postgres_queue.database.uri, "postgres://db/yorishiro");
    assert!(matches!(
        postgres_queue.queue,
        Some(QueueConfig::Postgres(queue)) if queue.uri == "postgres://db/yorishiro"
    ));

    guard.set("YORISHIRO_QUEUE_KIND", "Redis");
    guard.set("QUEUE_URL", "redis://queue.example.com:6379");

    let redis_queue = load(&Environment::Production).unwrap();

    assert_eq!(redis_queue.database.uri, "postgres://db/yorishiro");
    assert!(matches!(
        redis_queue.queue,
        Some(QueueConfig::Redis(queue)) if queue.uri == "redis://queue.example.com:6379"
    ));
}

/// Production defaults follow the database and queue pair: a SQLite writer or queue gains nothing from a wide pool or several workers, while PostgreSQL and Redis-compatible queues do.
#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn production_defaults_follow_the_database_and_queue_topology() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_QUEUE_WORKERS",
        "DB_MAX_CONNECTIONS",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");
    guard.remove("YORISHIRO_QUEUE_WORKERS");
    guard.remove("DB_MAX_CONNECTIONS");
    for (database, kind, queue, pool, workers) in [
        ("sqlite:///var/lib/y/a.sqlite3?mode=rwc", None, None, 10, 1),
        ("sqlite:/var/lib/y/a.sqlite3?mode=rwc", None, None, 10, 1),
        ("sqlite::memory:", None, None, 10, 1),
        (
            "sqlite:///var/lib/y/a.sqlite3?mode=rwc",
            Some("Redis"),
            Some("redis://redis:6379/0"),
            10,
            2,
        ),
        ("postgres://db/app", None, None, 100, 2),
        (
            "postgres://db/app",
            Some("Redis"),
            Some("redis://redis:6379/0"),
            100,
            2,
        ),
    ] {
        guard.set("DATABASE_URL", database);
        match kind {
            Some(kind) => guard.set("YORISHIRO_QUEUE_KIND", kind),
            None => guard.remove("YORISHIRO_QUEUE_KIND"),
        }
        match queue {
            Some(queue) => guard.set("QUEUE_URL", queue),
            None => guard.remove("QUEUE_URL"),
        }
        let config = load(&Environment::Production).unwrap();
        assert_eq!(config.database.max_connections, pool, "{database} pool");
        let actual = match config.queue.unwrap() {
            QueueConfig::Sqlite(queue) => queue.num_workers,
            QueueConfig::Redis(queue) => queue.num_workers,
            QueueConfig::Postgres(queue) => queue.num_workers,
            other => panic!("unexpected queue {other:?}"),
        };
        assert_eq!(actual, workers, "{database} {kind:?} workers");
    }
}

#[test]
#[serial(process_environment)]
fn sql_queue_connections_and_logging_are_independent_of_the_database() {
    let directory = tempfile::tempdir().unwrap();
    let guard = EnvGuard::capture(&[
        "LOCO_CONFIG_FOLDER",
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "DB_MIN_CONNECTIONS",
        "DB_MAX_CONNECTIONS",
        "DB_CONNECT_TIMEOUT",
        "DB_IDLE_TIMEOUT",
        "DB_LOGGING",
    ]);
    guard.set("LOCO_CONFIG_FOLDER", directory.path().as_os_str());
    guard.remove("YORISHIRO_QUEUE_KIND");
    guard.set("DB_MIN_CONNECTIONS", "2");
    guard.set("DB_MAX_CONNECTIONS", "7");
    guard.set("DB_CONNECT_TIMEOUT", "6000");
    guard.set("DB_IDLE_TIMEOUT", "8000");
    guard.set("DB_LOGGING", "true");
    for (database, queue) in [
        ("sqlite::memory:", "sqlite:///tmp/pool-queue.sqlite3"),
        ("postgres://db/app", "postgres://db/queue"),
    ] {
        guard.set("DATABASE_URL", database);
        guard.set("QUEUE_URL", queue);
        for env in [
            Environment::Development,
            Environment::Test,
            Environment::Production,
        ] {
            let name = format!("{env}.yaml");
            let template =
                std::fs::read_to_string(std::path::Path::new("config").join(&name)).unwrap();
            let configured = template
                .replace("  connect_timeout: 5000\n", "  connect_timeout: 2000\n  min_connections: 3\n  max_connections: 5\n  enable_logging: true\n")
                .replace("  idle_timeout: 60000\n", "  idle_timeout: 3000\n");
            for (expected, contents) in [
                ((1, 20, 5000, 60000, false), template),
                ((3, 5, 2000, 3000, true), configured),
            ] {
                std::fs::write(directory.path().join(&name), contents).unwrap();
                let config = load(&env).unwrap();
                assert_eq!(
                    (
                        config.database.min_connections,
                        config.database.max_connections,
                        config.database.connect_timeout,
                        config.database.idle_timeout,
                        config.database.enable_logging,
                    ),
                    (2, 7, 6000, 8000, true)
                );
                let actual = match config.queue.unwrap() {
                    QueueConfig::Sqlite(queue) => (
                        queue.min_connections,
                        queue.max_connections,
                        queue.connect_timeout,
                        queue.idle_timeout,
                        queue.enable_logging,
                    ),
                    QueueConfig::Postgres(queue) => (
                        queue.min_connections,
                        queue.max_connections,
                        queue.connect_timeout,
                        queue.idle_timeout,
                        queue.enable_logging,
                    ),
                    other => panic!("unexpected queue {other:?}"),
                };
                assert_eq!(actual, expected, "{database} {env}");
            }
        }
    }
    drop(guard);
}

/// Invalid SQL pairs fail during config loading, before any database or queue connection is opened.
#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn production_refuses_crossed_sql_queue_backends() {
    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "YORISHIRO_QUEUE_KIND",
        "YORISHIRO_EMBEDDING_PROVIDER",
    ]);
    guard.set("YORISHIRO_EMBEDDING_PROVIDER", "none");
    for (database, kind, queue) in [
        (
            "postgres://db/app",
            "Sqlite",
            "sqlite:///var/lib/y/q.sqlite3?mode=rwc",
        ),
        (
            "sqlite:///var/lib/y/a.sqlite3?mode=rwc",
            "Postgres",
            "postgres://queue/app",
        ),
    ] {
        guard.set("DATABASE_URL", database);
        guard.set("YORISHIRO_QUEUE_KIND", kind);
        guard.set("QUEUE_URL", queue);
        let loco_rs::Error::CustomError(_, detail) =
            load(&Environment::Production).expect_err("invalid pair must not boot")
        else {
            panic!("expected ValidationFailed");
        };
        assert_eq!(detail.errors.unwrap()["error"]["code"], "validation_failed");
    }
}

#[test]
fn audit_retention_out_of_range_names_the_setting() {
    let mut config = crate::sqlite_fixture_config("sqlite::memory:");
    config.settings.as_mut().unwrap()["limits"] =
        serde_json::json!({"audit_retention_days": u32::MAX});
    let error = yorishiro::data::config::validate(&config)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("audit_retention_days is out of range"),
        "{error}"
    );
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn mcp_allowed_hosts_load_and_reject_wildcards() {
    let guard = EnvGuard::capture(&["DATABASE_URL", "QUEUE_URL", "YORISHIRO_MCP_ALLOWED_HOSTS"]);
    guard.set("DATABASE_URL", "sqlite:///tmp/mcp-config.sqlite3?mode=rwc");
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/mcp-config-queue.sqlite3?mode=rwc",
    );
    guard.set(
        "YORISHIRO_MCP_ALLOWED_HOSTS",
        "mcp.example.com,10.0.0.4:5150",
    );
    let config = load(&Environment::Test).unwrap();
    let settings = config.settings::<serde_json::Value>().unwrap();
    assert_eq!(
        settings["mcp"]["allowed_hosts"],
        "mcp.example.com,10.0.0.4:5150"
    );

    guard.set("YORISHIRO_MCP_ALLOWED_HOSTS", "*");
    let error = load(&Environment::Test).expect_err("wildcard MCP hosts must be rejected");
    assert!(
        error.to_string().contains("wildcard hosts")
            || error.to_string().contains("wildcard MCP hosts"),
        "unexpected validation error: {error}"
    );
}

#[tokio::test]
#[serial(process_environment)]
#[expect(
    clippy::significant_drop_tightening,
    reason = "environment overrides remain active until this scope ends"
)]
async fn mcp_network_policy_follows_binding_and_validates_origins() {
    use axum::http::StatusCode;
    use rmcp::transport::streamable_http_server::{
        StreamableHttpService, session::local::LocalSessionManager,
    };
    use yorishiro::controllers::mcp::transport_config;

    struct EmptyServer;
    impl rmcp::ServerHandler for EmptyServer {}

    let guard = EnvGuard::capture(&[
        "DATABASE_URL",
        "QUEUE_URL",
        "BINDING",
        "YORISHIRO_MCP_ALLOWED_HOSTS",
        "YORISHIRO_ALLOWED_ORIGINS",
    ]);
    guard.set("DATABASE_URL", "sqlite:///tmp/mcp-policy.sqlite3?mode=rwc");
    guard.set(
        "QUEUE_URL",
        "sqlite:///tmp/mcp-policy-queue.sqlite3?mode=rwc",
    );
    guard.remove("BINDING");
    guard.remove("YORISHIRO_MCP_ALLOWED_HOSTS");
    guard.remove("YORISHIRO_ALLOWED_ORIGINS");
    let mut config = load(&Environment::Test).unwrap();
    assert_eq!(config.server.binding, "localhost");
    let production = load(&Environment::Production).unwrap();
    assert_eq!(production.server.binding, "localhost");

    for (binding, host, origin, expected) in [
        (
            "localhost",
            "localhost:5150",
            None,
            StatusCode::NOT_ACCEPTABLE,
        ),
        (
            "127.0.0.1",
            "127.0.0.1:5150",
            None,
            StatusCode::NOT_ACCEPTABLE,
        ),
        ("::1", "[::1]:5150", None, StatusCode::NOT_ACCEPTABLE),
        (
            "localhost",
            "untrusted.example.com",
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "192.0.2.10",
            "192.0.2.10:5150",
            None,
            StatusCode::NOT_ACCEPTABLE,
        ),
        ("192.0.2.10", "192.0.2.11:5150", None, StatusCode::FORBIDDEN),
        (
            "0.0.0.0",
            "example.com:5150",
            None,
            StatusCode::NOT_ACCEPTABLE,
        ),
        ("::", "example.com:5150", None, StatusCode::NOT_ACCEPTABLE),
        (
            "0.0.0.0",
            "example.com",
            Some("https://evil.example.com"),
            StatusCode::FORBIDDEN,
        ),
        (
            "localhost",
            "localhost",
            Some("null"),
            StatusCode::FORBIDDEN,
        ),
    ] {
        config.server.binding = binding.into();
        let service = StreamableHttpService::new(
            || Ok(EmptyServer),
            LocalSessionManager::default().into(),
            transport_config(&config).unwrap(),
        );
        let server =
            loco_rs::TestServer::new(axum::Router::new().fallback_service(service)).unwrap();
        let mut request = server.post("/").add_header("Host", host);
        if let Some(origin) = origin {
            request = request.add_header("Origin", origin);
        }
        let response = request.await;
        assert_eq!(
            response.status_code(),
            expected,
            "{binding} / {host} / {origin:?}"
        );
    }

    // A public listener with configured hosts checks them instead of accepting any Host.
    guard.set("YORISHIRO_MCP_ALLOWED_HOSTS", "mcp.example.com");
    let mut hosted = load(&Environment::Test).unwrap();
    hosted.server.binding = "0.0.0.0".into();
    for (host, expected) in [
        ("mcp.example.com", StatusCode::NOT_ACCEPTABLE),
        ("evil.example.com", StatusCode::FORBIDDEN),
    ] {
        let service = StreamableHttpService::new(
            || Ok(EmptyServer),
            LocalSessionManager::default().into(),
            transport_config(&hosted).unwrap(),
        );
        let server =
            loco_rs::TestServer::new(axum::Router::new().fallback_service(service)).unwrap();
        let response = server.post("/").add_header("Host", host).await;
        assert_eq!(response.status_code(), expected, "0.0.0.0 / {host}");
    }
    guard.remove("YORISHIRO_MCP_ALLOWED_HOSTS");

    guard.set("YORISHIRO_ALLOWED_ORIGINS", r#"["https://example.com"]"#);
    config = load(&Environment::Test).unwrap();
    let service = StreamableHttpService::new(
        || Ok(EmptyServer),
        LocalSessionManager::default().into(),
        transport_config(&config).unwrap(),
    );
    let cors = config
        .server
        .middlewares
        .cors
        .as_ref()
        .unwrap()
        .cors()
        .unwrap();
    let server = loco_rs::TestServer::new(
        axum::Router::new()
            .route("/rest", axum::routing::post(|| async { "ok" }))
            .nest_service("/mcp", service)
            .layer(cors),
    )
    .unwrap();
    for path in ["/rest", "/mcp"] {
        let response = server
            .method(axum::http::Method::OPTIONS, path)
            .add_header("Host", "localhost")
            .add_header("Origin", "https://example.com")
            .add_header("Access-Control-Request-Method", "POST")
            .add_header(
                "Access-Control-Request-Headers",
                "authorization,mcp-session-id",
            )
            .await;
        assert_eq!(response.status_code(), StatusCode::OK);
        assert_eq!(
            response.header("access-control-allow-origin"),
            "https://example.com"
        );
        let denied = server
            .method(axum::http::Method::OPTIONS, path)
            .add_header("Origin", "https://evil.example.com")
            .add_header("Access-Control-Request-Method", "POST")
            .await;
        assert!(!denied.headers().contains_key("access-control-allow-origin"));
    }
    let response = server
        .post("/mcp")
        .add_header("Host", "localhost")
        .add_header("Origin", "https://example.com")
        .await;
    assert_eq!(response.status_code(), StatusCode::NOT_ACCEPTABLE);
    let wrong_port = server
        .post("/mcp")
        .add_header("Host", "localhost")
        .add_header("Origin", "https://example.com:8443")
        .await;
    assert_eq!(wrong_port.status_code(), StatusCode::FORBIDDEN);
    for origin in [
        "*",
        "example.com",
        "https://example.com:443/path",
        "null",
        "https://user@example.com",
        "https://*.example.com",
        "https://example.com?x=1",
        "https://example.com/",
    ] {
        guard.set(
            "YORISHIRO_ALLOWED_ORIGINS",
            serde_json::to_string(&[origin]).unwrap(),
        );
        assert!(load(&Environment::Test).is_err(), "{origin}");
    }
}
