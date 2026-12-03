//! Queue provider, dispatcher and relay lifecycle wiring.

use std::sync::Arc;
use std::time::Duration;

use loco_rs::app::AppContext;
use loco_rs::bgworker::Queue;
use tokio_util::task::AbortOnDropHandle;

const POLL_WRITE_INTERVAL: Duration = Duration::from_secs(5);
const POLL_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

struct PollRecorder {
    _task: AbortOnDropHandle<()>,
}

pub(crate) async fn observe_polls(ctx: &AppContext, queue: &Queue) {
    if ctx.shared_store.get_ref::<PollRecorder>().is_some() {
        return;
    }
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
    queue
        .observe_polls(Arc::new(move |tags| {
            if !tags.is_empty()
                && let Ok(permit) = sender.try_reserve()
            {
                permit.send((tags.to_vec(), crate::data::time::now().fixed_offset()));
            }
        }))
        .await;
    let db = ctx.db.clone();
    let task = tokio::spawn(async move {
        while let Some((tags, observed_at)) = receiver.recv().await {
            let write = crate::models::queue_worker_polls::record(&db, &tags, observed_at);
            match tokio::time::timeout(POLL_WRITE_TIMEOUT, write).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => tracing::warn!(%error, "could not record queue poll"),
                Err(_) => tracing::warn!("recording queue poll timed out"),
            }
            tokio::time::sleep(POLL_WRITE_INTERVAL).await;
        }
    });
    ctx.shared_store.insert(PollRecorder {
        _task: AbortOnDropHandle::new(task),
    });
}

pub(crate) fn install(ctx: &AppContext) {
    ctx.shared_store
        .insert(crate::workers::queue::default_queue_policy());
}

struct Relay {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

pub(crate) fn start_relay(ctx: &AppContext) -> loco_rs::Result<()> {
    if ctx.shared_store.get_ref::<Relay>().is_some() {
        return Ok(());
    }
    let settings = crate::data::settings::configured(ctx)?;
    let poll_interval = settings.dispatch.poll_interval();
    let ctx_for_task = ctx.clone();
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            if *stopped.borrow() {
                break;
            }
            crate::workers::dispatch::recover_pending_while(&ctx_for_task, || !*stopped.borrow())
                .await;
            tokio::select! {
                _ = stopped.changed() => break,
                () = tokio::time::sleep(poll_interval) => {}
            }
        }
    });
    ctx.shared_store.insert(Relay { stop, task });
    Ok(())
}

pub(crate) async fn shutdown(ctx: &AppContext) {
    drop(ctx.shared_store.remove::<PollRecorder>());
    if let Some(Relay { stop, task }) = ctx.shared_store.remove::<Relay>() {
        let _ = stop.send(true);
        if let Err(error) = task.await {
            tracing::error!(%error, "dispatch relay failed during shutdown");
        }
    }
}
