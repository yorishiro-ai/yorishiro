//! Which process roles build the embedding provider.

use loco_rs::{app::Hooks, boot::StartMode, environment::Environment};

const UNKNOWN_MODEL: &str = "nonexistent-model-that-does-not-exist";

fn unknown_model_config(dir: &tempfile::TempDir) -> loco_rs::config::Config {
    let (uri, queue_uri) = sqlite_uris(dir);
    let mut config: loco_rs::config::Config = serde_yaml::from_str(
        &minimal_config_with_unknown_model(&uri, &queue_uri, UNKNOWN_MODEL),
    )
    .unwrap();
    config.database.auto_migrate = true;
    config
}

/// The server boots with a local provider that could never load, because it never builds one, and its liveness probe does not depend on a model.
#[tokio::test]
async fn the_server_boots_without_building_a_provider() {
    let dir = tempfile::tempdir().unwrap();
    let boot = yorishiro::App::boot(
        StartMode::ServerOnly,
        &Environment::Test,
        unknown_model_config(&dir),
    )
    .await
    .expect("a server must not need the embedding model");

    let router = boot.router.expect("a server builds a router");
    let server = loco_rs::TestServer::new(
        router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .unwrap();
    for probe in ["/_ping", "/_health"] {
        assert_eq!(server.get(probe).await.status_code(), 200, "{probe}");
    }
}

/// Application and queue databases private to one test, so parallel tests share no file.
fn sqlite_uris(dir: &tempfile::TempDir) -> (String, String) {
    let uri = |name: &str| format!("sqlite://{}?mode=rwc", dir.path().join(name).display());
    (uri("app.sqlite3"), uri("queue.sqlite3"))
}

fn minimal_config_with_unknown_model(uri: &str, queue_uri: &str, model_name: &str) -> String {
    format!(
        "logger:\n  enable: true\n  pretty_backtrace: false\n  level: info\n  format: compact\nserver:\n  port: 5150\n  binding: localhost\n  host: http://localhost\ndatabase:\n  uri: {uri}\n  enable_logging: false\n  connect_timeout: 500\n  idle_timeout: 500\n  min_connections: 1\n  max_connections: 10\n  auto_migrate: false\nqueue:\n  kind: Sqlite\n  uri: {queue_uri}\n  num_workers: 1\nworkers:\n  mode: BackgroundQueue\nsettings:\n  max_tenants: 1\n  embedding:\n    provider: local\n    dimensions: 768\n    local_model: {model_name}\n    api_key: \"\"\n    send_dimensions_param: false\n    local_max_sequence_length: 512\n  rate_limit:\n    auth_max_requests: 10\n    auth_window_seconds: 60\n    search_tokens_per_minute: 100000\n  db_load_guard:\n    threshold: 0\n    sustain_seconds: 30\n    poll_seconds: 5\n"
    )
}
