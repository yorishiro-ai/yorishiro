//! The real binary, run in the roles that must not load an embedding model.

use std::process::{Command, Output};

fn yorishiro(dir: &std::path::Path, args: &[&str]) -> Output {
    yorishiro_command(dir)
        .args(args)
        .output()
        .expect("run yorishiro")
}

fn yorishiro_command(dir: &std::path::Path) -> Command {
    let uri = |name: &str| format!("sqlite://{}?mode=rwc", dir.join(name).display());
    let mut command = Command::new(env!("CARGO_BIN_EXE_yorishiro"));
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("LOCO_ENV", "test")
        .env("DATABASE_URL", uri("app.sqlite3"))
        .env("QUEUE_URL", uri("queue.sqlite3"))
        .env("YORISHIRO_QUEUE_WORKERS", "2")
        .env("RUST_LOG", "yorishiro=warn")
        .env("YORISHIRO_MAX_TENANTS", "123")
        .env("YORISHIRO_EMBEDDING_PROVIDER", "local")
        .env(
            "YORISHIRO_LOCAL_MODEL",
            "nonexistent-model-that-does-not-exist",
        );
    command
}

/// Durable application jobs must start without loading an embedding model.
#[tokio::test]
async fn a_job_consumer_does_not_build_the_embedding_provider() {
    use futures::FutureExt;

    crate::requests::boot_request::<yorishiro::App, _, _>(|request, ctx| async move {
        let fixture = crate::requests::fixtures::TestTenant::create(
            &request,
            &ctx,
            crate::requests::fixtures::TenantArgs::default(),
        )
        .await;
        let accepted = request
            .post("/api/import-jobs")
            .add_header("Authorization", format!("Bearer {}", fixture.api_key))
            .text("")
            .await;
        accepted.assert_status(axum::http::StatusCode::ACCEPTED);
        let id = accepted.json::<serde_json::Value>()["import_job_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let dir = tempfile::tempdir().unwrap();
        let mut config = ctx.config.clone();
        config.database.auto_migrate = false;
        config.database.dangerously_truncate = false;
        config.database.dangerously_recreate = false;
        let settings = config.settings.as_mut().unwrap();
        settings["embedding"]["provider"] = serde_json::json!("local");
        settings["embedding"]["base_url"] = serde_json::Value::Null;
        settings["embedding"]["local_model"] =
            serde_json::json!("nonexistent-model-that-does-not-exist");
        std::fs::write(
            dir.path().join("development.yaml"),
            serde_yaml::to_string(&config).unwrap(),
        )
        .unwrap();
        let log_path = dir.path().join("jobs.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_yorishiro"))
            .args(["start", "--worker=job-target:shared"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("LOCO_ENV", "development")
            .env("LOCO_CONFIG_FOLDER", dir.path())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let child = std::cell::RefCell::new(child);
        let outcome = std::panic::AssertUnwindSafe(crate::requests::jobs::try_wait_until(
            std::time::Duration::from_secs(20),
            || async {
                assert!(
                    child.borrow_mut().try_wait().unwrap().is_none(),
                    "job consumer exited before completing import"
                );
                let response = request
                    .get(&format!("/api/import-jobs/{id}"))
                    .add_header("Authorization", format!("Bearer {}", fixture.api_key))
                    .await;
                response.assert_status(axum::http::StatusCode::OK);
                let status = response.json::<serde_json::Value>();
                assert_ne!(status["status"], "failed", "{status}");
                (status["status"] == "completed").then_some(())
            },
        ))
        .catch_unwind()
        .await;
        let mut child = child.into_inner();
        if child.try_wait().unwrap().is_none() {
            child.kill().unwrap();
        }
        child.wait().unwrap();
        if !matches!(&outcome, Ok(Some(()))) {
            eprintln!(
                "job consumer log: {}",
                std::fs::read_to_string(log_path).unwrap()
            );
        }
        match outcome {
            Ok(result) => {
                result.expect("CLI job consumer completes a production import without a model");
            }
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
    .await;
}

fn combined(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
#[serial_test::serial(process_environment)]
fn scheduler_lists_the_reindex_job_from_loco_yaml() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("test.yaml"),
        include_str!("../../config/test.yaml"),
    )
    .unwrap();
    for (schedule, run_on_start) in [("0 * * * * *", true), ("0 0 3 * * *", false)] {
        if !run_on_start {
            std::fs::write(
                dir.path().join("test.local.yaml"),
                format!("scheduler:\n  jobs:\n    reindex_scheduler:\n      schedule: '{schedule}'\n      run_on_start: false\n"),
            ).unwrap();
        }
        let output = yorishiro_command(dir.path())
            .env("LOCO_CONFIG_FOLDER", dir.path())
            .env_remove("SCHEDULER_CONFIG")
            .args(["scheduler", "--list"])
            .output()
            .unwrap();
        let text = combined(&output);
        assert!(output.status.success(), "{text}");
        assert!(
            text.lines()
                .any(|line| line.split_whitespace().nth(1) == Some("purge_expired_sessions")),
            "{text}"
        );
        let row = text
            .lines()
            .find(|line| line.split_whitespace().nth(1) == Some("reindex_scheduler"))
            .expect("reindex job is listed");
        assert_eq!(
            row.split_whitespace().nth(2),
            Some(if run_on_start { "true" } else { "false" }),
            "{row}"
        );
        assert!(row.contains(schedule), "{row}");
    }
}

#[test]
#[serial_test::serial(process_environment)]
fn maintenance_reports_the_persisted_retry_after_at_the_storage_limit() {
    let dir = tempfile::tempdir().unwrap();
    let migrated = yorishiro(dir.path(), &["db", "migrate"]);
    assert!(migrated.status.success(), "{}", combined(&migrated));

    for input in ["retry_after:2147483647", "retry_after:2147483648"] {
        let set = yorishiro(
            dir.path(),
            &["task", "maintenance", "mode:read_only", input],
        );
        assert!(set.status.success(), "{}", combined(&set));
        // These are task parameters, not flags for the Loco start command.
        let status = yorishiro(
            dir.path(),
            &["task", "maintenance_status", "start", "--all"],
        );
        assert!(status.status.success(), "{}", combined(&status));
        assert!(
            combined(&status).contains("retry_after=2147483647s"),
            "{}",
            combined(&status)
        );
        assert!(
            combined(&set).contains("Retry-After 2147483647s"),
            "{input}: {}",
            combined(&set)
        );
    }
}

/// An accepted worker start reaches provider construction, which fails on this test's unknown model.
fn assert_accepted(dir: &std::path::Path, args: &[&str]) {
    let output = yorishiro(dir, args);
    assert!(!output.status.success(), "{args:?}");
    let message = combined(&output);
    assert!(
        message.contains("not a known local model"),
        "{args:?} was refused before the provider was built: {message}"
    );
    assert!(
        message.contains("queue.num_workers is 2 on a SQLite queue"),
        "{args:?} did not log the startup advisory: {message}"
    );
    if !cfg!(feature = "enterprise") {
        assert!(
            message.contains("YORISHIRO_MAX_TENANTS is ignored"),
            "{args:?} did not log the tenant cap advisory: {message}"
        );
    }
}

/// A start that is refused says why and builds nothing: the unknown model never gets to fail it.
fn assert_refused(dir: &std::path::Path, args: &[&str], reason: &str) {
    let output = yorishiro(dir, args);
    assert!(!output.status.success(), "{args:?} must be refused");
    let message = combined(&output);
    assert!(message.contains(reason), "{args:?}: {message}");
    assert!(
        message.contains("worker-target:shared"),
        "{args:?} names the target to use: {message}"
    );
    assert!(
        !message.contains("not a known local model"),
        "{args:?} was refused before the provider was built: {message}"
    );
}

/// Loco passes explicit worker targets through to Yorishiro in worker-only and scheduler modes.
#[test]
#[serial_test::serial(process_environment)]
fn a_worker_start_uses_the_targets_parsed_by_loco() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["start", "--worker=worker-target:shared"],
        vec![
            "start",
            "--worker=worker-target:shared,worker-target:official",
            "--scheduler",
        ],
    ] {
        assert_accepted(dir.path(), &args);
    }
}

/// A bare `--worker` names no target, and a process that serves nothing would sit idle, so it is refused rather than given a default.
#[test]
#[serial_test::serial(process_environment)]
fn a_worker_started_without_a_target_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        vec!["start", "--worker"],
        vec!["start", "--worker", "--scheduler"],
    ] {
        assert_refused(&dir.path().join("unavailable"), &args, "names no target");
    }
}

/// A tag that names no target is refused before anything is built, rather than starting a worker that waits for jobs nobody sends it.
#[test]
#[serial_test::serial(process_environment)]
fn a_worker_started_with_an_invalid_target_is_refused_before_it_builds_anything() {
    let dir = tempfile::tempdir().unwrap();
    for tag in [
        "worker-class:shared",
        "query-embedding",
        "infer-fill",
        "worker-target:other",
        "worker-target:tenant:not-a-uuid",
        "worker-target:tenant:0198F3A0-0000-7000-8000-00000000000A",
    ] {
        assert_refused(
            dir.path(),
            &["start", &format!("--worker={tag}")],
            "invalid worker target",
        );
    }
    assert_refused(
        dir.path(),
        &[
            "start",
            "--worker=worker-target:shared,worker-class:official",
        ],
        "invalid worker target",
    );
    assert_refused(
        dir.path(),
        &["start", "--worker=job-target:shared,worker-target:shared"],
        "invalid worker target",
    );
}

/// Loco gives these modes no tags, and every job Yorishiro enqueues is tagged, so their workers would sit idle.
#[test]
#[serial_test::serial(process_environment)]
fn a_start_that_runs_workers_without_a_target_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    for args in [vec!["start", "--all"], vec!["start", "--server-and-worker"]] {
        assert_refused(dir.path(), &args, "cannot be given a worker target");
    }
}

/// Commands that start no worker are not read for targets, so an unrelated command line never fails on them.
#[test]
#[serial_test::serial(process_environment)]
fn commands_that_start_no_worker_are_not_affected() {
    let dir = tempfile::tempdir().unwrap();
    for args in [vec!["routes"], vec!["version"]] {
        let output = yorishiro(dir.path(), &args);
        assert!(output.status.success(), "{args:?}: {}", combined(&output));
    }
}
