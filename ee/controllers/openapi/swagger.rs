//! Leaves the enterprise operations out of the served document while no licence is active.

use std::sync::{Arc, Weak};

use loco_rs::app::{AppContext, SharedStore};

use crate::controllers::openapi::swagger::DocumentPolicy;
use crate::edition::ee::controllers::middleware::edition;

/// Every enterprise route group carries the `enterprise` tag.
struct LicensedDocument(
    /// The policy is stored in the shared store, so a strong reference would keep the store alive.
    Weak<SharedStore>,
);

impl DocumentPolicy for LicensedDocument {
    fn hidden_tag(&self) -> Option<&'static str> {
        (!edition::active_in_weak(&self.0)).then_some("enterprise")
    }
}

pub(crate) fn install(ctx: &AppContext) {
    let policy: Arc<dyn DocumentPolicy> =
        Arc::new(LicensedDocument(Arc::downgrade(&ctx.shared_store)));
    ctx.shared_store.insert(policy);
}
