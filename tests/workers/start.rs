/// `settings.processes` sizes one role without moving the others.
#[test]
fn each_role_takes_its_own_workers_and_pool() {
    use loco_rs::{app::Hooks, boot::StartMode};

    let mut shared = crate::sqlite_fixture_config("sqlite::memory:");
    shared.settings.as_mut().unwrap()["processes"] = serde_json::json!({
        "worker": {"num_workers": 4, "max_connections": 7},
        "jobs": {"num_workers": 3},
    });
    let workers = |config: &loco_rs::config::Config| {
        let Some(loco_rs::config::QueueConfig::Sqlite(queue)) = config.queue.as_ref() else {
            panic!("SQLite fixture must configure a SQLite queue");
        };
        queue.num_workers
    };
    let start = |mode| {
        let mut config = shared.clone();
        yorishiro::App::configure_start(&mode, &mut config).unwrap();
        (workers(&config), config.database.max_connections)
    };
    let unchanged = (workers(&shared), shared.database.max_connections);
    let only = |tag: &str| StartMode::WorkerOnly {
        tags: vec![tag.into()],
    };
    assert_eq!(start(only("worker-target:shared")), (4, 7));
    assert_eq!(start(only("job-target:shared")), (3, unchanged.1));
    assert_eq!(start(StartMode::ServerOnly), unchanged);
}
