//! Licence state, composed after the base installer.
//!
//! Authentication is edition-neutral: key resolution is the base `DefaultAuthenticator`.

use std::sync::Arc;

use loco_rs::app::AppContext;

use crate::edition::ee::controllers::middleware::edition::LicenceState;

pub(crate) fn install(ctx: &AppContext) {
    ctx.shared_store
        .insert(Arc::new(LicenceState::from_config(&ctx.config)));
}
