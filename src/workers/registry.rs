//! The background workers a process registers with Loco, by consumer role.
//!
//! A worker type states no tags and no queue: which workers receive a job is the job's [`WorkerTarget`], chosen when it is enqueued, and which targets a process serves is chosen when it starts.

use loco_rs::Result;
use loco_rs::app::AppContext;
use loco_rs::bgworker::{BackgroundWorker, Queue};

use crate::data::settings::ConsumerRole;
use crate::workers::embedding_sync::EmbeddingSyncWorker;
use crate::workers::fill_defaults::FillDefaultsWorker;
use crate::workers::import::ImportWorker;
use crate::workers::query_embedding::QueryEmbeddingWorker;
use crate::workers::reindex::ReindexWorker;
use crate::workers::target::WorkerTarget;
use crate::workers::undo::UndoWorker;

pub(crate) async fn connect(ctx: &AppContext, queue: &Queue, role: ConsumerRole) -> Result<()> {
    match role {
        ConsumerRole::Embedding => {
            queue.register(EmbeddingSyncWorker::build(ctx)).await?;
            queue.register(ReindexWorker::build(ctx)).await?;
            queue.register(QueryEmbeddingWorker::build(ctx)).await
        }
        ConsumerRole::Jobs => {
            queue.register(FillDefaultsWorker::build(ctx)).await?;
            queue.register(UndoWorker::build(ctx)).await?;
            queue.register(ImportWorker::build(ctx)).await
        }
    }
}

/// The tag that sends the worker named `name` to `target`, among the processes of the role that registers it.
pub(crate) fn routing_tag(name: &str, target: WorkerTarget) -> String {
    let embedding = [
        EmbeddingSyncWorker::class_name(),
        ReindexWorker::class_name(),
        QueryEmbeddingWorker::class_name(),
    ];
    if embedding.iter().any(|worker| worker == name) {
        target.tag()
    } else {
        target.job_tag()
    }
}
