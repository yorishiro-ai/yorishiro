//! Validates application worker targets after Loco has parsed the command line.

use std::fmt;

use loco_rs::boot::StartMode;

use super::target::{WorkerTarget, targets_for_start};

#[derive(Clone, PartialEq, Eq)]
enum WorkerStart {
    NoWorkers,
    Targets(Vec<WorkerTarget>),
    Jobs(Vec<WorkerTarget>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StartError(String);

impl fmt::Display for StartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for StartError {}

fn worker_start_from_mode(mode: &StartMode) -> Result<WorkerStart, StartError> {
    match mode {
        StartMode::WorkerOnly { tags } | StartMode::WorkerAndScheduler { tags } => {
            if tags.first().is_some_and(|tag| tag.starts_with("job-target:")) {
                let targets = tags.iter().map(|tag| WorkerTarget::parse_job_tag(tag))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| StartError(error.to_string()))?;
                return Ok(WorkerStart::Jobs(targets));
            }
            targets_for_start(tags)
                .map(WorkerStart::Targets)
                .map_err(|error| StartError(error.to_string()))
        }
        StartMode::ServerAndWorker | StartMode::All => Err(StartError(
            "`--all` and `--server-and-worker` start workers that cannot be given a worker target, so they would take none of Yorishiro's jobs; run the workers as a separate process with `start --worker=worker-target:shared`".into(),
        )),
        StartMode::ServerOnly | StartMode::ServerAndScheduler => Ok(WorkerStart::NoWorkers),
    }
}

pub fn configure(config: &mut loco_rs::config::Config, mode: &StartMode) -> loco_rs::Result<()> {
    let start = worker_start_from_mode(mode).map_err(loco_rs::Error::wrap)?;
    configure_start(config, start)
}

fn configure_start(
    config: &mut loco_rs::config::Config,
    start: WorkerStart,
) -> loco_rs::Result<()> {
    use crate::data::settings::{ConsumerRole, Settings};
    use loco_rs::config::QueueConfig;

    let processes = config.settings::<Settings>()?.processes;
    let process = match start {
        WorkerStart::NoWorkers => processes.server,
        WorkerStart::Jobs(_) => processes.jobs,
        WorkerStart::Targets(_) => processes.worker,
    };
    if let Some(max_connections) = process.max_connections {
        config.database.max_connections = max_connections.get();
    }
    if let Some(num_workers) = process.num_workers {
        match config.queue.as_mut() {
            Some(QueueConfig::Postgres(queue)) => queue.num_workers = num_workers.get(),
            Some(QueueConfig::Redis(queue)) => queue.num_workers = num_workers.get(),
            Some(QueueConfig::Sqlite(queue)) => queue.num_workers = num_workers.get(),
            _ => {}
        }
    }

    let (queues, role): (Vec<String>, ConsumerRole) = match start {
        WorkerStart::NoWorkers => (Vec::new(), ConsumerRole::default()),
        WorkerStart::Jobs(targets) => (
            targets.iter().map(|target| target.job_tag()).collect(),
            ConsumerRole::Jobs,
        ),
        WorkerStart::Targets(targets) => (
            targets.iter().map(|target| target.queue()).collect(),
            ConsumerRole::Embedding,
        ),
    };
    if !queues.is_empty() {
        crate::data::config::serve_worker_queues(config, &queues);
    }
    let settings = config.settings.get_or_insert_with(|| serde_json::json!({}));
    settings["consumer_role"] = serde_json::json!(role);
    settings["served_worker_queues"] = serde_json::json!(queues);
    Ok(())
}
