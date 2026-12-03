//! The authoritative list of background workers this process registers with Loco.
//!
//! A worker type states no tags and no queue: which workers receive a job is the job's [`crate::workers::target::WorkerTarget`], chosen when it is enqueued, and which targets a process serves is chosen when it starts.
//! The registry only says which handlers a process can run, by Loco's class name.
//!
//! [`WorkerRegistry::community`] is the baseline.
//! An edition adds its own workers by calling [`WorkerRegistry::register`] on it from the composition root, which is the only place that knows which editions exist.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use loco_rs::app::AppContext;
use loco_rs::bgworker::{BackgroundWorker, Queue};
use loco_rs::{Error, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::data::settings::ConsumerRole;
use crate::workers::embedding_sync::{EmbeddingSyncArgs, EmbeddingSyncWorker};
use crate::workers::fill_defaults::{FillDefaultsArgs, FillDefaultsWorker};
use crate::workers::query_embedding::{QueryEmbeddingArgs, QueryEmbeddingWorker};
use crate::workers::reindex::{ReindexArgs, ReindexWorker};
use crate::workers::undo::{UndoArgs, UndoWorker};

use super::target::WorkerTarget;

type ConnectFn =
    for<'a> fn(&'a AppContext, &'a Queue) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

fn connect<'a, A, W>(
    ctx: &'a AppContext,
    queue: &'a Queue,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>
where
    A: Serialize + DeserializeOwned + Send + Sync + 'static,
    W: BackgroundWorker<A> + 'static,
{
    Box::pin(async move { queue.register(W::build(ctx)).await })
}

struct WorkerRegistration {
    class_name: String,
    role: ConsumerRole,
    connect: ConnectFn,
}

#[derive(Default)]
pub struct WorkerRegistry {
    registrations: Vec<WorkerRegistration>,
}

impl WorkerRegistry {
    #[must_use]
    pub fn community() -> Self {
        Self::default()
            .register_for::<EmbeddingSyncArgs, EmbeddingSyncWorker>(ConsumerRole::Embedding)
            .register_for::<ReindexArgs, ReindexWorker>(ConsumerRole::Embedding)
            .register_for::<QueryEmbeddingArgs, QueryEmbeddingWorker>(ConsumerRole::Embedding)
            .register::<FillDefaultsArgs, FillDefaultsWorker>()
            .register::<UndoArgs, UndoWorker>()
            .register::<super::import::ImportArgs, super::import::ImportWorker>()
    }

    /// # Panics
    /// Panics if `W` is already registered, since Loco keys handlers by class name and a second registration would silently replace the first.
    #[must_use]
    pub fn register<A, W>(self) -> Self
    where
        A: Serialize + DeserializeOwned + Send + Sync + 'static,
        W: BackgroundWorker<A> + 'static,
    {
        self.register_for::<A, W>(ConsumerRole::Jobs)
    }

    fn register_for<A, W>(mut self, role: ConsumerRole) -> Self
    where
        A: Serialize + DeserializeOwned + Send + Sync + 'static,
        W: BackgroundWorker<A> + 'static,
    {
        let class_name = W::class_name();
        assert!(
            self.registrations
                .iter()
                .all(|existing| existing.class_name != class_name),
            "duplicate background worker: {class_name}"
        );
        self.registrations.push(WorkerRegistration {
            class_name,
            role,
            connect: connect::<A, W>,
        });
        self
    }

    pub(crate) async fn connect(
        &self,
        ctx: &AppContext,
        queue: &Queue,
        role: ConsumerRole,
    ) -> Result<()> {
        for registration in &self.registrations {
            if registration.role == role {
                (registration.connect)(ctx, queue).await?;
            }
        }
        Ok(())
    }
}

pub(crate) fn configured(ctx: &AppContext) -> Result<Arc<WorkerRegistry>> {
    ctx.shared_store
        .get::<Arc<WorkerRegistry>>()
        .ok_or_else(|| Error::string("background worker registry is not initialized"))
}

pub(crate) fn routing_tag(ctx: &AppContext, name: &str, target: WorkerTarget) -> Result<String> {
    let registry = configured(ctx)?;
    let role = registry
        .registrations
        .iter()
        .find(|registration| registration.class_name == name)
        .map_or(ConsumerRole::Jobs, |registration| registration.role);
    Ok(match role {
        ConsumerRole::Embedding => target.tag(),
        ConsumerRole::Jobs => target.job_tag(),
    })
}
