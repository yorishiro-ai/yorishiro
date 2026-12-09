//! The name each background job is recorded under on its queue lifecycle row, in the audit trail and in job results.
//! One place, so a branch on a job and the worker that enqueues it cannot drift apart.

pub(crate) const EMBEDDING_SYNC: &str = "embedding_sync";
pub(crate) const FILL_DEFAULTS: &str = "fill_defaults";
pub(crate) const IMPORT: &str = "import";
pub(crate) const REINDEX: &str = "reindex";
pub(crate) const STARTUP_REINDEX: &str = "startup_reindex";
pub(crate) const UNDO: &str = "undo";
