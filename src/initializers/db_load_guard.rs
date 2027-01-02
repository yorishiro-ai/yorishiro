//! Automatic read-only mode under sustained PostgreSQL connection load.
//!
//! This is an opt-in safeguard because changing a deployment-wide maintenance state without an operator request is a significant operational action.
//! It samples connections on the identity pool, requires a sustained threshold before acting, and marks the maintenance state it owns so it never overrides an operator.

use std::time::{Duration, Instant};

use axum::Router as AxumRouter;
use loco_rs::prelude::async_trait;
use loco_rs::{
    Result,
    app::{AppContext, Initializer},
};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval};

use crate::db::{self, DbHandle};
use crate::error::YorishiroError;
use crate::models::system_maintenance::{self, AUTO_REASON, MaintenanceMode, MaintenanceState};

/// `after_routes` runs only for start modes that build a router, so queue workers never run it.
/// Settings enable the monitor, and the shutdown hook stops it before application resources close.
pub(crate) struct LoadGuard;

#[async_trait]
impl Initializer for LoadGuard {
    fn name(&self) -> String {
        "db_load_guard".into()
    }

    async fn after_routes(&self, router: AxumRouter, ctx: &AppContext) -> Result<AxumRouter> {
        let settings = crate::data::settings::configured(ctx)?;
        if !db::is_sqlite(&ctx.db)
            && let Some(config) = LoadGuardConfig::from_settings(&settings.db_load_guard)
        {
            let task_ctx = ctx.clone();
            let task = tokio::spawn(async move { run(task_ctx, config).await });
            ctx.shared_store.insert(Monitor(task));
        }
        Ok(router)
    }
}

struct Monitor(JoinHandle<()>);

pub(crate) async fn shutdown(ctx: &AppContext) {
    if let Some(Monitor(task)) = ctx.shared_store.remove::<Monitor>() {
        task.abort();
        let _ = task.await;
    }
}

pub(crate) struct LoadGuardConfig {
    /// Active connections at or above which the database counts as busy.
    threshold: i64,
    /// How long the database must remain busy or quiet before changing mode.
    sustain: Duration,
    /// Time between activity samples.
    poll: Duration,
}

impl LoadGuardConfig {
    /// A zero `settings.db_load_guard.threshold` disables the guard.
    pub(crate) const fn from_settings(
        settings: &crate::data::settings::DbLoadGuard,
    ) -> Option<Self> {
        if settings.threshold <= 0 {
            return None;
        }

        Some(Self {
            threshold: settings.threshold,
            sustain: Duration::from_secs(settings.sustain_seconds.get()),
            poll: Duration::from_secs(settings.poll_seconds.get()),
        })
    }
}

#[must_use]
pub fn decide(
    current: &MaintenanceState,
    busy_for: Duration,
    quiet_for: Duration,
    sustain: Duration,
) -> Option<MaintenanceMode> {
    match current.mode {
        MaintenanceMode::Off if busy_for >= sustain => Some(MaintenanceMode::ReadOnly),
        MaintenanceMode::ReadOnly if current.guard_owned && quiet_for >= sustain => {
            Some(MaintenanceMode::Off)
        }
        _ => None,
    }
}

#[derive(Default)]
pub struct LoadHistory {
    busy_since: Option<Instant>,
    quiet_since: Option<Instant>,
}

impl LoadHistory {
    const fn reset(&mut self) {
        self.busy_since = None;
        self.quiet_since = None;
    }

    pub fn observe(&mut self, busy: bool, now: Instant) -> (Duration, Duration) {
        if busy {
            if self.busy_since.is_none() {
                self.busy_since = Some(now);
            }
            self.quiet_since = None;
        } else {
            if self.quiet_since.is_none() {
                self.quiet_since = Some(now);
            }
            self.busy_since = None;
        }

        (
            self.busy_since.map_or(Duration::ZERO, |since| now - since),
            self.quiet_since.map_or(Duration::ZERO, |since| now - since),
        )
    }
}

pub enum StepOutcome {
    Continue,
    Transition {
        current: MaintenanceState,
        mode: MaintenanceMode,
    },
}

pub fn run_step(
    history: &mut LoadHistory,
    active: Result<i64, ()>,
    current: Result<MaintenanceState, ()>,
    threshold: i64,
    sustain: Duration,
    now: Instant,
) -> StepOutcome {
    let Ok(active) = active else {
        history.reset();
        return StepOutcome::Continue;
    };

    let (busy_for, quiet_for) = history.observe(active >= threshold, now);
    let Ok(current) = current else {
        history.reset();
        return StepOutcome::Continue;
    };

    let Some(mode) = decide(&current, busy_for, quiet_for, sustain) else {
        return StepOutcome::Continue;
    };
    StepOutcome::Transition { current, mode }
}

fn database_handle(ctx: &AppContext) -> Result<DbHandle, YorishiroError> {
    ctx.shared_store.get::<DbHandle>().ok_or_else(|| {
        YorishiroError::Internal("db_load_guard: DbHandle not found in shared_store".into())
    })
}

async fn run(ctx: AppContext, config: LoadGuardConfig) {
    let handle = match database_handle(&ctx) {
        Ok(handle) => handle,
        Err(error) => {
            tracing::warn!(%error, "db_load_guard: cannot start monitor");
            return;
        }
    };
    let mut ticker = interval(config.poll);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut history = LoadHistory::default();

    loop {
        ticker.tick().await;
        let active = match db::active_connections(&handle.identity).await {
            Ok(active) => Ok(active),
            Err(error) => {
                tracing::warn!(error = %error, "db_load_guard: could not read pg_stat_activity");
                Err(())
            }
        };
        let current = match active {
            Ok(_) => match system_maintenance::get(&ctx.db).await {
                Ok(current) => Ok(current),
                Err(error) => {
                    tracing::warn!(error = %error, "db_load_guard: could not read maintenance state");
                    Err(())
                }
            },
            Err(()) => Err(()),
        };
        match run_step(
            &mut history,
            active,
            current,
            config.threshold,
            config.sustain,
            Instant::now(),
        ) {
            StepOutcome::Continue => {}
            StepOutcome::Transition { current, mode } => {
                let reason = (mode == MaintenanceMode::ReadOnly).then(|| AUTO_REASON.to_string());
                match system_maintenance::set_if_current(
                    &ctx.db,
                    &current,
                    mode,
                    current.retry_after,
                    reason,
                )
                .await
                {
                    Ok(true) => {
                        tracing::warn!(active_connections = active.unwrap_or_default(), threshold = config.threshold, mode = ?mode, "db_load_guard: switched maintenance mode");
                        history.reset();
                    }
                    Ok(false) => tracing::info!(
                        "db_load_guard: maintenance state changed concurrently; transition skipped"
                    ),
                    Err(error) => {
                        tracing::error!(error = %error, "db_load_guard: could not switch maintenance mode");
                    }
                }
            }
        }
    }
}

pub(crate) async fn check_once(ctx: &AppContext) -> Result<()> {
    let settings = crate::data::settings::configured(ctx)?;
    let Some(config) = LoadGuardConfig::from_settings(&settings.db_load_guard) else {
        return Ok(());
    };
    let active = if db::is_sqlite(&ctx.db) {
        0
    } else {
        db::active_connections(&database_handle(ctx)?.identity).await?
    };
    tracing::info!(
        active_connections = active,
        threshold = config.threshold,
        "db_load_guard: check completed"
    );
    Ok(())
}
