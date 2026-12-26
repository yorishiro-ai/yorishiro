//! Licence state, composed after the base installer.
//!
//! Authentication is edition-neutral: key resolution is the base `DefaultAuthenticator`.

use std::sync::Arc;

use loco_rs::app::AppContext;

use crate::db::is_sqlite;
use crate::edition::ee::controllers::middleware::edition::LicenceState;

pub(crate) fn install(ctx: &AppContext) {
    let state = LicenceState::from_config(&ctx.config);
    let active = state.is_active();
    ctx.shared_store.insert(Arc::new(state));
    if active && is_sqlite(&ctx.db) {
        tracing::warn!(
            "browsing the marketplace and publishing a template version are unavailable on SQLite \
             and return backend_unsupported (501). Point DATABASE_URL at PostgreSQL to use them"
        );
    }
}
