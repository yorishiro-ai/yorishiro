//! Operation-time quota limits supplied by the active edition, and how they combine with operator-set limits.

use std::sync::Arc;

use loco_rs::app::AppContext;
use loco_rs::prelude::async_trait;
use uuid::Uuid;

use crate::YorishiroError;

#[derive(Clone, Copy, Default)]
pub(crate) struct Quotas {
    pub(crate) workspaces: Option<i32>,
    pub(crate) entities: Option<i32>,
}

/// Supplies the plan-based limits of one tenant.
///
/// An edition installs its own in `shared_store`; a deployment without one has operator-set limits only.
#[async_trait]
pub(crate) trait QuotaPolicy: Send + Sync {
    async fn quotas(&self, ctx: &AppContext, tenant_id: Uuid) -> Result<Quotas, YorishiroError>;
}

pub(crate) async fn for_tenant(
    ctx: &AppContext,
    tenant_id: Uuid,
) -> Result<Quotas, YorishiroError> {
    match ctx.shared_store.get::<Arc<dyn QuotaPolicy>>() {
        Some(policy) => policy.quotas(ctx, tenant_id).await,
        None => Ok(Quotas::default()),
    }
}

pub(crate) fn effective_limit(manual: Option<i32>, policy: Option<i32>) -> Option<i32> {
    match (manual, policy) {
        (Some(manual), Some(policy)) => Some(manual.min(policy)),
        (manual, policy) => manual.or(policy),
    }
}
