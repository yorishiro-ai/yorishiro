//! Queue provider, dispatcher and relay lifecycle wiring.

use loco_rs::app::AppContext;

pub(crate) fn install(ctx: &AppContext) {
    ctx.shared_store
        .insert(crate::workers::queue::default_queue_policy());
}

struct Relay {
    stop: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub(crate) fn start_relay(ctx: &AppContext) -> loco_rs::Result<()> {
    if ctx.shared_store.get_ref::<Relay>().is_some() {
        return Ok(());
    }
    let settings = crate::data::settings::configured(ctx)?;
    let poll_interval = settings.dispatch.poll_interval();
    let ctx_for_task = ctx.clone();
    let stop = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn({
        let stop = stop.clone();
        async move {
            loop {
                if stop.is_cancelled() {
                    break;
                }
                if let Err(error) =
                    crate::workers::dispatch::recover_pending_while(&ctx_for_task, || {
                        !stop.is_cancelled()
                    })
                    .await
                {
                    tracing::error!(%error, "dispatch outbox: recovery scan failed");
                }
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(poll_interval) => {}
                }
            }
        }
    });
    ctx.shared_store.insert(Relay { stop, task });
    Ok(())
}

pub(crate) async fn shutdown(ctx: &AppContext) {
    if let Some(Relay { stop, task }) = ctx.shared_store.remove::<Relay>() {
        stop.cancel();
        if let Err(error) = task.await {
            tracing::error!(%error, "dispatch relay failed during shutdown");
        }
    }
}
